import { expect } from '@playwright/test'
import { test, stopProxy } from './management-fixture'
import { createServer } from 'node:http'
import { once } from 'node:events'
import type { ClientErrorPage, ForestPage, RootChangesPage } from '../src/lib/generated/admin/types.gen'

// Uses the production setup/session APIs; even a delayed detail comes from the real server.
test('real Chromium selects, switches and closes native HTTP observation scopes', async ({
  page,
  context,
  instance: ready,
}) => {
  const provider = createServer((request, response) => {
    if (request.method === 'GET' && request.url?.endsWith('/models')) {
      response.writeHead(200, { 'content-type': 'application/json' })
      response.end(
        JSON.stringify({
          object: 'list',
          data: [{ id: 'synthetic', object: 'model', created: 1, owned_by: 'synthetic' }],
        }),
      )
      return
    }
    let body = ''
    request.on('data', (chunk) => {
      body += chunk.toString()
    })
    request.on('end', () => {
      const payload = JSON.parse(body) as { stream?: boolean; messages?: Array<{ content: string }> }
      const text = payload.messages?.at(-1)?.content ?? 'synthetic answer'
      const usage = {
        prompt_tokens: 600,
        completion_tokens: 600,
        total_tokens: 1200,
        prompt_tokens_details: { cached_tokens: 0 },
      }
      if (payload.stream) {
        response.writeHead(200, { 'content-type': 'text/event-stream' })
        const chunk = (delta: object, finish_reason: string | null, usage?: object) => ({
          id: 'synthetic-completion',
          object: 'chat.completion.chunk',
          created: 1,
          model: 'synthetic',
          choices: [{ index: 0, delta, finish_reason }],
          ...(usage ? { usage } : {}),
        })
        response.end(
          `data: ${JSON.stringify(chunk({ role: 'assistant', content: text }, null))}\n\ndata: ${JSON.stringify(chunk({}, 'stop', usage))}\n\ndata: [DONE]\n\n`,
        )
        return
      }
      response.writeHead(200, { 'content-type': 'application/json' })
      response.end(
        JSON.stringify({
          id: 'synthetic-completion',
          object: 'chat.completion',
          created: 1,
          model: 'synthetic',
          choices: [{ index: 0, message: { role: 'assistant', content: text }, finish_reason: 'stop' }],
          usage,
        }),
      )
    })
  })
  provider.listen(0, '127.0.0.1')
  await once(provider, 'listening')
  try {
    const { api } = ready
    const address = provider.address()
    if (!address || typeof address === 'string') throw new Error('Local provider has no TCP address')
    const service = await api<{ id: string }>('/providers', 'POST', {
      name: 'isolated synthetic provider',
      source: {
        type: 'custom',
        vendor: 'custom',
        channel: 'default',
        protocol: 'openai-compatible',
        base_url: `http://127.0.0.1:${address.port}`,
      },
      credential: { type: 'api_key', value: 'synthetic-only' },
      vendor_options: {},
    })
    await api(`/providers/${service.id}/models`, 'POST', {
      model_id: 'synthetic',
      metadata: { name: 'Browser synthetic model', modalities: { input: ['text'], output: ['text'] } },
    })
    const model = await api<{ id: string }>('/models', 'POST', {
      model_id: 'browser-synthetic',
      purpose: 'inference',
      display_name: 'Browser synthetic',
      targets: [{ backend_kind: 'provider', provider_id: service.id, model: 'synthetic' }],
    })
    const project = await api<{ id: string }>('/projects', 'POST', {
      name: 'Browser inference',
      allow_all_models: false,
      model_ids: [model.id],
    })
    const clientKey = await api<{ id: string; key: string }>('/api-keys', 'POST', {
      name: 'isolated inference key',
      project_id: project.id,
    })
    const expected = ['Selected A 中文 e\u0301 👩🏽‍💻', 'Selected B safe **Markdown**']
    const interactions: Array<{ id: string; text: string }> = []
    for (const text of expected) {
      const result = await context.request.post(`${ready.origin}/v1/chat/completions`, {
        headers: { Authorization: `Bearer ${clientKey.key}` },
        data: { model: 'browser-synthetic', messages: [{ role: 'user', content: text }] },
      })
      expect(result.ok()).toBe(true)
      let id: string | undefined
      await expect
        .poll(async () => {
          const forest = await api<ForestPage>(
            `/observations/interactions?start_at=${Date.now() - 60_000}&end_at=${Date.now() + 60_000}&limit=30&model=${model.id}`,
          )
          const members = forest.roots.flatMap(
            (root: { interactions: Array<{ id: string; status: string }> }) => root.interactions,
          )
          id = members.find(
            (item: { id: string; status: string }) =>
              item.status === 'completed' && !interactions.some((previous) => previous.id === item.id),
          )?.id
          return id
        })
        .toBeDefined()
      interactions.push({ id: id!, text })
    }
    const scopeRequests: string[] = []
    page.on('request', (request) => {
      if (/\/interactions\/[^/]+\/live(?:\?|$)/.test(request.url())) scopeRequests.push(request.url())
    })
    for (const [index, selected] of interactions.entries()) {
      await page.evaluate((locale) => localStorage.setItem('stravia-locale', locale), index === 0 ? 'en-US' : 'zh-CN')
      await page.emulateMedia({ reducedMotion: index === 0 ? 'no-preference' : 'reduce' })
      await page.setViewportSize(index === 0 ? { width: 1280, height: 800 } : { width: 320, height: 740 })
      await page.goto(`${ready.origin}/logs?interaction=${selected.id}`)
      await expect(page).toHaveURL(`${ready.origin}/admin/logs?interaction=${selected.id}`)
      const details = page
        .locator('[aria-label="Observation details"]:visible, [role="dialog"]:visible')
        .filter({ has: page.getByRole('log') })
      await expect(details.getByRole('log')).toContainText(selected.text.replaceAll('**', ''))
      await expect.poll(() => scopeRequests.some((url) => url.includes(`/interactions/${selected.id}/live`))).toBe(true)
      await page.keyboard.press('Escape')
      await expect(details).toHaveCount(0)
    }
    expect(
      scopeRequests.every((url) =>
        interactions.some((item: { id: string }) => url.includes(`/interactions/${item.id}/live`)),
      ),
    ).toBe(true)
    await page.evaluate(() => localStorage.setItem('stravia-locale', 'en-US'))
    await page.setViewportSize({ width: 1280, height: 800 })
    const beta = await api<{ id: string }>('/projects', 'POST', { name: 'Beta archive', allow_all_models: true })
    const selected = interactions[0]
    const start = Date.now() - 300_000
    const end = Date.now() + 300_000
    const windowQuery = `start_at=${start}&end_at=${end}`
    const projectLogs = `${ready.origin}/projects/${project.id}/logs?${windowQuery}&interaction=${selected.id}`
    await page.goto(projectLogs)
    await expect(page.getByRole('log')).toContainText(selected.text)
    await expect
      .poll(() => scopeRequests.some((url) => new URL(url).searchParams.get('project_id') === project.id))
      .toBe(true)
    await api(`/api-keys/${clientKey.id}/rebind`, 'POST', { project_id: beta.id })
    const list = `/observations/interactions?${windowQuery}&api_key=${clientKey.id}&limit=1`
    const first = await api<ForestPage>(`${list}&project_id=${project.id}`)
    expect(first.root_total).toBe(2)
    expect(first.next_cursor).toBeTruthy()
    const next = await api<ForestPage>(`${list}&project_id=${project.id}&cursor=${first.next_cursor}`)
    expect(next.roots[0].id).not.toBe(first.roots[0].id)
    expect((await api<ForestPage>(`${list}&project_id=${beta.id}`)).root_total).toBe(0)
    const resource = `/observations/interactions/${selected.id}`
    const changes = await api<RootChangesPage>('/observations/interactions/changes', 'POST', {
      filters: { project_id: beta.id },
      roots: [{ root_id: first.roots[0].id, after_sequence: 0, known_interactions: [] }],
    })
    expect(changes.root_total).toBe(0)
    expect(changes.changes[0].interactions).toEqual([])
    expect(changes.changes[0].last_active_at).toBe(0)
    await expect(api(`/observations/history?project_id=${beta.id}`, 'DELETE')).rejects.toThrow(': 400')
    for (const suffix of ['', '/events', '/debug-bundle-tickets']) {
      const denied = api(
        `${resource}${suffix}?project_id=${beta.id}`,
        suffix.endsWith('tickets') ? 'POST' : 'GET',
        suffix.endsWith('tickets') ? {} : undefined,
      )
      await expect(denied).rejects.toThrow(': 404')
    }
    const switchToBeta = async () => {
      await page.getByRole('button', { name: 'Switch project: Browser inference' }).click()
      await page.getByRole('searchbox', { name: 'Search projects' }).fill('Beta archive')
      await page.getByRole('link', { name: 'Beta archive', exact: true }).click()
      await expect(page).toHaveURL(
        (url) =>
          url.pathname === `/projects/${beta.id}/logs` &&
          !url.searchParams.has('interaction') &&
          url.searchParams.get('start_at') === String(start) &&
          url.searchParams.get('end_at') === String(end),
      )
    }
    await switchToBeta()
    await expect(page.getByRole('log')).toHaveCount(0)
    await expect(page.getByRole('tab', { name: 'Platform errors' })).toHaveCount(0)
    await page.getByRole('group', { name: 'Time range', exact: true }).locator('button[aria-expanded]').click()
    await page.locator('[data-date-time-range-picker]').getByRole('button', { name: '30 minutes' }).click()
    await expect(page).toHaveURL((url) => url.searchParams.get('duration_ms') === '1800000')
    await page.getByRole('tab', { name: 'Client Errors', exact: true }).click()
    await expect(page.getByRole('status').getByText('Live', { exact: true })).toBeVisible()
    await expect(page.getByRole('button', { name: /^Choose date and time range: 30 minutes .* → Live$/ })).toBeVisible()
    // 确认新项目的首次列表已完成，再验证 SSE 驱动的增量刷新。
    await expect(page.getByText('No client errors', { exact: true })).toBeVisible()
    const fail = async (key: string, model: string) => {
      const response = await context.request.post(`${ready.origin}/v1/responses`, {
        headers: { Authorization: `Bearer ${key}` },
        data: { model, input: 'scope test' },
      })
      expect(response.ok()).toBe(false)
    }
    const other = await api<{ key: string }>('/api-keys', 'POST', { name: 'old scope', project_id: project.id })
    await fail(other.key, 'excluded-alpha-error')
    await fail(clientKey.key, 'included-beta-error')
    await expect(page.getByRole('table')).toContainText('included-beta-error')
    await expect(page.getByRole('table')).not.toContainText('excluded-alpha-error')
    const errors = await api<ClientErrorPage>(`/observations/client-errors?${windowQuery}&project_id=${beta.id}`)
    expect(errors.total).toBe(1)
    const failedRequest = errors.items[0]
    expect(failedRequest.model).toBe('included-beta-error')
    const errorPath = `/observations/client-errors/${failedRequest.kind}/${failedRequest.id}`
    await expect(api(`${errorPath}?project_id=${project.id}`)).rejects.toThrow(': 404')
    await page.goto(projectLogs)
    await expect(page.getByRole('log')).toContainText(selected.text)
    // Delay the real HTTP response until after switching. Never synthesize observation data.
    const { promise: gate, resolve: release } = Promise.withResolvers<void>()
    const { promise: pending, resolve: arrived } = Promise.withResolvers<void>()
    const { promise: fulfilled, resolve: delivered } = Promise.withResolvers<void>()
    try {
      await page.route(
        (url) => url.pathname === `/api/v1${resource}`,
        async (route) => {
          try {
            const response = await route.fetch()
            arrived()
            await gate
            await route.fulfill({ response })
          } finally {
            delivered()
          }
        },
        { times: 1 },
      )
      await page.reload()
      await pending
      await switchToBeta()
      release()
      await fulfilled
    } finally {
      release()
    }
    await expect(page.getByText('Fixed range', { exact: true })).toBeVisible()
    await expect(page.getByText('No interaction chains yet', { exact: true })).toBeVisible()
    await expect(page.getByRole('log')).toHaveCount(0)
    // Two genuine rejected client requests create separate persisted diagnostic records.
    // No provider is needed: unknown routes are real zero-output failures, not injected observations.
    const key = await api<{ key: string }>('/api-keys', 'POST', { name: 'isolated browser observation key' })
    for (const model of ['browser-rejected-a', 'browser-rejected-b']) {
      const response = await context.request.post(`${ready.origin}/v1/responses`, {
        headers: { Authorization: `Bearer ${key.key}` },
        data: { model, input: 'isolated synthetic request' },
      })
      expect(response.ok()).toBe(false)
    }
    await expect
      .poll(async () => {
        const failed = await api<ClientErrorPage>(
          `/observations/client-errors?start_at=${Date.now() - 60_000}&end_at=${Date.now() + 60_000}&limit=30`,
        )
        return failed.items.map((item: { model: string | null }) => item.model)
      })
      .toEqual(expect.arrayContaining(['browser-rejected-a', 'browser-rejected-b']))
    const observationRequests: string[] = []
    page.on('request', (request) => {
      if (request.url().includes('/observations/')) observationRequests.push(request.url())
    })
    await page.goto(`${ready.origin}/admin/logs`)
    await page.getByRole('tab', { name: 'Client Errors', exact: true }).click()
    const table = page.getByRole('table')
    await expect(table).toContainText('browser-rejected-a')
    await expect(table).toContainText('browser-rejected-b')
    const rows = table.getByRole('row').filter({ has: page.getByRole('button') })
    await rows.filter({ hasText: 'browser-rejected-a' }).getByRole('button').first().click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector).toContainText('browser-rejected-a')
    await inspector.getByRole('button', { name: 'Close', exact: true }).click()
    await rows.filter({ hasText: 'browser-rejected-b' }).getByRole('button').first().click()
    await expect(inspector).toContainText('browser-rejected-b')
    await expect(inspector).not.toContainText('browser-rejected-a')
    await inspector.getByRole('button', { name: 'Close', exact: true }).click()
    await expect(inspector).toHaveCount(0)
    expect(observationRequests.some((url) => url.includes('/summary'))).toBe(false)
    expect(observationRequests.some((url) => /\/interactions\/[^/]+\/live/.test(url))).toBe(false)
  } finally {
    await stopProxy(provider)
  }
})
