import { expect, test, type Locator, type Page } from '@playwright/test'
import { prepareApp } from './prepare-app'

type StreamRequest = {
  body: { input: unknown[]; model: string; reasoning?: { summary: string; effort?: string } }
  authorization: string | null
  aborted: boolean
}
type StreamHarness = {
  requests: StreamRequest[]
  emit: (index: number, event: Record<string, unknown>, close?: boolean) => void
  fail: (index: number, status: number, message: string) => void
}
declare global {
  interface Window {
    consoleStreams: StreamHarness
    chatXss?: boolean
  }
}

const model = {
  id: 'console-model',
  model_id: 'console-model',
  display_name: 'Console model',
  purpose: 'inference',
  is_enabled: true,
  supported_thinking_levels: ['low', 'high'],
  default_thinking_level: 'low',
  supports_image_input: true,
  targets: [{ backend_kind: 'provider', enabled: true, provider_id: 'provider-console' }],
  created_at: '2026-01-01T00:00:00Z',
}
const key = {
  id: 'key-console',
  project_id: 'default',
  name: 'Console key',
  key: 'sk-console-test-only',
  is_enabled: true,
  expires_at: null as string | null,
  allow_all_models: false,
  model_ids: ['console-model'],
  rpm_limit: null,
  transparent_injection_enabled: false,
  transparent_injections: [],
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}

test.beforeEach(async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 })
})

async function prepareChat(page: Page) {
  await prepareApp(page)
  const catalog = { models: [model], keys: [key] }
  const projects = [
    { id: 'default', name: 'Alpha', allow_all_models: true, model_ids: [], is_enabled: true, is_default: true },
    { id: 'second', name: 'Beta', allow_all_models: true, model_ids: [], is_enabled: true, is_default: false },
  ]
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: projects, total: projects.length } } }),
  )
  for (const project of projects) {
    await page.route('**/api/v1/projects/' + project.id, (route) => route.fulfill({ json: { data: project } }))
    await page.route('**/api/v1/projects/' + project.id + '/models', (route) =>
      route.fulfill({ json: { data: catalog.models } }),
    )
  }
  await page.route('**/api/v1/api-keys**', (route) => {
    const url = new URL(route.request().url())
    const keys = catalog.keys.filter((item) => item.project_id === url.searchParams.get('project_id'))
    const id = url.pathname.split('/')[4]
    const previews = keys.map(({ key, ...item }) => ({ ...item, key_preview: '••••••••' }))
    const data = url.pathname.endsWith('/reveal')
      ? keys.find((item) => item.id === id)
      : id
        ? previews.find((item) => item.id === id)
        : { items: previews, total: keys.length }
    return data ? route.fulfill({ json: { data } }) : route.fulfill({ status: 404, json: { error: 'Not found' } })
  })
  // Intercept at the page fetch seam: the preview server deliberately returns
  // 502 for /v1, and Playwright route.fulfill cannot expose a controllable stream.
  await page.addInitScript(() => {
    const originalFetch = window.fetch.bind(window)
    const controllers: ReadableStreamDefaultController<Uint8Array>[] = []
    const encoder = new TextEncoder()
    const requests: StreamRequest[] = []
    const harness: StreamHarness = {
      requests,
      emit(index, event, close = false) {
        controllers[index].enqueue(encoder.encode(`event: ${String(event.type)}\ndata: ${JSON.stringify(event)}\n\n`))
        if (close) controllers[index].close()
      },
      fail(index, status, message) {
        harness.emit(
          index,
          { type: 'response.failed', response: { status: 'failed', error: { status, message } } },
          true,
        )
      },
    }
    window.consoleStreams = harness
    window.fetch = async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = input instanceof Request ? input.url : String(input)
      if (new URL(url, location.origin).pathname !== '/v1/responses') return originalFetch(input, init)
      if (typeof init?.body !== 'string') throw new Error('Console request body must be JSON text')
      const request: StreamRequest = {
        body: JSON.parse(init.body),
        authorization: new Headers(init.headers).get('authorization'),
        aborted: false,
      }
      const index = requests.push(request) - 1
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          controllers[index] = controller
          init?.signal?.addEventListener(
            'abort',
            () => {
              request.aborted = true
              try {
                controller.error(new DOMException('Aborted', 'AbortError'))
              } catch {
                /* Already closed. */
              }
            },
            { once: true },
          )
        },
      })
      return new Response(body, { headers: { 'content-type': 'text/event-stream' } })
    }
  })
  return catalog
}

async function openClearAll(page: Page) {
  await page.getByRole('main').getByRole('button', { name: 'More actions', exact: true }).click()
  await page.getByRole('menuitem', { name: 'Clear all conversations', exact: true }).click()
}
async function requests(page: Page) {
  return page.evaluate(() => window.consoleStreams.requests)
}
async function emit(page: Page, index: number, event: Record<string, unknown>, close = false) {
  await page.evaluate(({ index, event, close }) => window.consoleStreams.emit(index, event, close), {
    index,
    event,
    close,
  })
}
async function send(page: Page, text: string, count: number) {
  await page.getByRole('textbox', { name: 'Message', exact: true }).fill(text)
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  await expect.poll(async () => (await requests(page)).length).toBe(count)
  await expect(page).toHaveURL(/conversation=/)
}
function response(text: string) {
  const output: Record<string, unknown>[] = [
    {
      type: 'message',
      id: 'answer',
      role: 'assistant',
      status: 'completed',
      content: [{ type: 'output_text', text, annotations: [] }],
    },
  ]
  return {
    status: 'completed',
    model: 'console-model',
    output,
    usage: { input_tokens: 11, input_tokens_details: { cached_tokens: 4 } as Record<string, number>, output_tokens: 7 },
  }
}
async function complete(page: Page, index: number, text: string, status = 'completed') {
  await emit(
    page,
    index,
    {
      type: `response.${status}`,
      response: {
        ...response(text),
        status,
        ...(status === 'incomplete' ? { incomplete_details: { reason: 'max_output_tokens' } } : {}),
      },
    },
    true,
  )
  await expect(page.getByRole('button', { name: 'Stop', exact: true })).toHaveCount(0)
}

const imageBytes = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a9l8AAAAASUVORK5CYII=',
  'base64',
)
const imageData = `data:image/png;base64,${imageBytes.toString('base64')}`

for (const locale of ['zh-CN', 'en-US'] as const) {
  test(`localizes tool activity during streaming and when reopening history (${locale})`, async ({ page }) => {
    const zh = locale === 'zh-CN'
    const prompt = zh ? '查一下最近的 Rust 发布说明' : 'Find the latest Rust release notes'
    const query = 'latest Rust release'
    const search = zh ? '联网搜索' : 'Web search'
    const searchTitle = `${search}${zh ? '：' : ': '}${query}`
    await prepareChat(page)
    await page.addInitScript((language) => localStorage.setItem('stravia-locale', language), locale)
    await page.goto('/projects/default/chat')
    await page.getByRole('textbox', { name: zh ? '消息' : 'Message', exact: true }).fill(prompt)
    await page.getByRole('button', { name: zh ? '发送' : 'Send', exact: true }).click()
    await expect.poll(async () => (await requests(page)).length).toBe(1)

    const liveItem = {
      id: 'rs_search',
      type: 'reasoning',
      summary: [],
      stravia_activity: {
        activity_id: 'search',
        tool_name: 'StraviaRead',
        title: `Searching: ${query}`,
        kind: 'web_search',
        status: 'running',
      },
    }
    await emit(page, 0, { type: 'response.output_item.added', output_index: 0, item: liveItem })
    const activity = page.locator('[data-activity-id="rs_search"]')
    await expect(activity.getByText(search, { exact: true })).toBeVisible()
    await expect(activity.getByText(zh ? '执行中' : 'Running', { exact: true })).toBeVisible()
    await emit(page, 0, {
      type: 'response.reasoning_summary_text.delta',
      output_index: 0,
      item_id: liveItem.id,
      delta: `[Stravia · StraviaRead] Searching: ${query}\n[Stravia · StraviaRead] ↻ searching`,
    })

    const finishedItem = {
      ...liveItem,
      stravia_activity: {
        ...liveItem.stravia_activity,
        status: 'completed',
        elapsed_ms: 6000,
        steps: [{ phase: 'searching' }],
        result: { kind: 'web_search', query, sources: [{ url: 'https://blog.rust-lang.org/', title: 'Rust Blog' }] },
      },
    }
    await emit(page, 0, { type: 'response.output_item.done', output_index: 0, item: finishedItem })
    const terminal = response('Rust release notes')
    await emit(
      page,
      0,
      { type: 'response.completed', response: { ...terminal, output: [finishedItem, ...terminal.output] } },
      true,
    )
    const details = activity.getByRole('button', { name: `${searchTitle}${zh ? '（已完成）' : ' (Completed)'}` })
    await expect(details).toBeVisible()
    await expect(activity.getByText(zh ? '6.0 秒' : '6.0 s', { exact: true })).toBeVisible()
    await details.press('Enter')
    await expect(activity.getByText(zh ? '检索中' : 'Searching', { exact: true })).toBeVisible()
    await expect(activity.getByRole('link', { name: 'Rust Blog' })).toHaveAttribute(
      'href',
      'https://blog.rust-lang.org/',
    )
    await page.reload()
    await expect(details).toBeVisible()
  })
}

test('title row, messages and composer stay at the 56rem reading width while the content container widens', async ({
  page,
}) => {
  await prepareChat(page)
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/projects/default/chat')
  await send(page, 'Measure the reading column', 1)
  await complete(page, 0, 'Reading column answer')
  const title = page.getByRole('heading', { level: 1 }).locator('xpath=..')
  const answer = page.getByRole('article', { name: 'Assistant response' })
  const composer = page.getByRole('textbox', { name: 'Message', exact: true }).locator('xpath=ancestor::form')
  const userMessage = page.getByRole('article', { name: 'Your message' })
  const expectUserRightAligned = async () => {
    await expect
      .poll(async () => {
        const [composerBox, ...messageBoxes] = await Promise.all(
          [composer, userMessage, userMessage.locator('.user-bubble'), userMessage.locator('.message-meta')].map(
            async (locator) => (await locator.boundingBox())!,
          ),
        )
        return messageBoxes.map((box) => Math.round(box.x + box.width - composerBox.x - composerBox.width))
      })
      .toEqual([0, 0, 0])
  }
  const main = page.getByRole('main')
  const container = main.locator('> div')
  for (const viewport of [
    { width: 1440, height: 900 },
    { width: 2560, height: 1440 },
  ]) {
    await page.setViewportSize(viewport)
    const containerWidth = Math.min(1920, (await main.boundingBox())!.width - 2 * 16)
    await expect.poll(async () => Math.round((await container.boundingBox())!.width)).toBe(containerWidth)
    await expect
      .poll(() =>
        Promise.all([title, answer, composer].map(async (locator) => Math.round((await locator.boundingBox())!.width))),
      )
      .toEqual([896, 896, 896])
    const [titleBox, answerBox, composerBox] = await Promise.all(
      [title, answer, composer].map(async (locator) => (await locator.boundingBox())!),
    )
    expect(titleBox.x).toBeCloseTo(answerBox.x, 0)
    expect(composerBox.x).toBeCloseTo(answerBox.x, 0)
    await expectUserRightAligned()
  }
  for (const width of [320, 500, 965]) {
    await page.setViewportSize({ width, height: 900 })
    await expectUserRightAligned()
  }
})

test.describe('mobile viewport', () => {
  test.use({ isMobile: true, hasTouch: true })

  test('mobile composer remains visible and usable as viewport height changes', async ({ page }) => {
    await prepareChat(page)
    await page.setViewportSize({ width: 390, height: 650 })
    await page.goto('/projects/default/chat')
    const composer = page.getByRole('textbox', { name: 'Message', exact: true })
    await expect(composer).toBeVisible()
    const expectControlsInViewport = async () => {
      await expect
        .poll(() =>
          page.evaluate(() => {
            const viewport = window.visualViewport!
            const controls = document.querySelector('.composer-dock')!.getBoundingClientRect()
            return {
              topVisible: controls.top >= viewport.offsetTop,
              bottomVisible: controls.bottom <= viewport.offsetTop + viewport.height + 1,
              documentFits: document.documentElement.scrollHeight <= window.innerHeight + 1,
            }
          }),
        )
        .toEqual({ topVisible: true, bottomVisible: true, documentFits: true })
    }
    await expectControlsInViewport()
    await send(page, 'Mobile viewport question', 1)
    await complete(page, 0, Array.from({ length: 30 }, (_, index) => `Answer paragraph ${index}.`).join('\n\n'))
    await composer.fill('Next mobile question')
    await expectControlsInViewport()
    for (const height of [830, 430, 650]) {
      await page.setViewportSize({ width: 390, height })
      await expectControlsInViewport()
    }
    await page.getByRole('button', { name: 'Send', exact: true }).click()
    await expect.poll(async () => (await requests(page)).length).toBe(2)
    await complete(page, 1, 'Mobile controls remain usable')
  })
})

test('chat, image attachments and diagrams work without crypto.randomUUID', async ({ page }) => {
  await prepareChat(page)
  await page.addInitScript(() => {
    Object.defineProperty(crypto, 'randomUUID', { configurable: true, value: undefined })
  })
  await page.goto('/projects/default/chat')
  await send(page, 'Start without the secure-context UUID API', 1)
  await complete(page, 0, 'First answer')
  await page.getByRole('button', { name: 'Add images', exact: true }).click()
  await page
    .locator('input[type=file]')
    .setInputFiles({ name: 'http-image.png', mimeType: 'image/png', buffer: imageBytes })
  await expect(page.getByRole('img', { name: 'http-image.png', exact: true })).toBeVisible()
  await send(page, 'Draw the image flow', 2)
  const diagram = '```mermaid\nflowchart LR\n  Image --> Answer\n```'
  await complete(page, 1, diagram)
  await expect(page.locator('.markdown-fragment-block > svg')).toBeVisible()
  const conversationUrl = page.url()
  await page.reload()
  await expect(page).toHaveURL(conversationUrl)
  await expect(
    page.getByRole('article', { name: 'Your message' }).getByRole('img', { name: 'http-image.png', exact: true }),
  ).toBeVisible()
  await expect(page.locator('.markdown-fragment-block > svg')).toBeVisible()
})

test('images require text and survive refresh, replay, failure, retry, regeneration and deletion', async ({ page }) => {
  await prepareChat(page)
  await page.goto('/projects/default/chat')
  await page.getByRole('button', { name: 'Add images', exact: true }).click()
  await page.locator('input[type=file]').setInputFiles([
    { name: 'first.png', mimeType: 'image/png', buffer: imageBytes },
    { name: 'second.png', mimeType: 'image/png', buffer: imageBytes },
  ])
  await expect(page.getByRole('img', { name: 'first.png', exact: true })).toBeVisible()
  await expect(page.getByRole('img', { name: 'second.png', exact: true })).toBeVisible()
  await page.getByRole('button', { name: 'Remove second.png', exact: true }).click()
  await expect(page.getByRole('img', { name: 'second.png', exact: true })).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Send', exact: true })).toBeDisabled()
  await send(page, 'Read the original screenshot', 1)
  const firstInput = {
    role: 'user',
    content: [
      { type: 'input_text', text: 'Read the original screenshot' },
      { type: 'input_image', image_url: imageData },
    ],
  }
  expect((await requests(page))[0].body.input).toEqual([firstInput])
  await complete(page, 0, 'The screenshot is preserved')
  await page.reload()
  const user = page.getByRole('article', { name: 'Your message' })
  await expect(user.getByRole('img', { name: 'first.png', exact: true })).toBeVisible()
  expect(await user.getByRole('img', { name: 'first.png' }).getAttribute('src')).toBe(imageData)
  await send(page, 'Use the same screenshot again', 1)
  expect((await requests(page))[0].body.input[0]).toEqual(firstInput)
  await page.evaluate(() => window.consoleStreams.fail(0, 400, 'Synthetic media rejection'))
  await expect(page.getByRole('alert')).toContainText('Synthetic media rejection')
  await expect(page.getByRole('textbox', { name: 'Message', exact: true })).toHaveValue('Use the same screenshot again')
  await page.getByRole('button', { name: 'Retry', exact: true }).click()
  await expect.poll(async () => (await requests(page)).length).toBe(2)
  expect((await requests(page))[1].body.input[0]).toEqual(firstInput)
  await complete(page, 1, 'Recovered with original image')
  await page.getByRole('button', { name: 'Regenerate', exact: true }).click()
  await expect.poll(async () => (await requests(page)).length).toBe(3)
  expect((await requests(page))[2].body.input[0]).toEqual(firstInput)
  await complete(page, 2, 'Regenerated with original image')
  await page.getByRole('button', { name: 'Conversation actions', exact: true }).click()
  await page.getByRole('menuitem', { name: 'Delete', exact: true }).click()
  await page.getByRole('alertdialog').getByRole('button', { name: 'Delete', exact: true }).click()
  await expect(user).toHaveCount(0)
  await page.reload()
  await expect(page.getByRole('img', { name: 'first.png', exact: true })).toHaveCount(0)
})

test('paste and drop preserve original images, reject other files and block image-incompatible replay', async ({
  page,
}) => {
  const catalog = await prepareChat(page)
  catalog.models.push({
    ...model,
    id: 'text-model',
    model_id: 'text-model',
    display_name: 'Text model',
    supports_image_input: false,
  })
  catalog.keys[0].model_ids.push('text-model')
  await page.goto('/projects/default/chat')
  await page.getByRole('button', { name: 'Model and reasoning effort', exact: true }).click()
  await page.getByRole('option', { name: /^Console model/ }).click()
  await expect(page.getByRole('slider', { name: 'Reasoning effort', exact: true })).toBeVisible()
  await page.keyboard.press('Escape')
  await page.getByRole('textbox', { name: 'Message', exact: true }).fill('Keep this image draft')
  await page.evaluate((base64) => {
    const bytes = Uint8Array.from(atob(base64), (character) => character.charCodeAt(0))
    const paste = new DataTransfer()
    paste.items.add(new File([bytes], 'pasted.png', { type: 'image/png' }))
    document
      .querySelector('textarea')!
      .dispatchEvent(new ClipboardEvent('paste', { bubbles: true, clipboardData: paste }))
  }, imageBytes.toString('base64'))
  await expect(page.getByRole('img', { name: 'pasted.png', exact: true })).toBeVisible()
  await page.evaluate((base64) => {
    const drop = new DataTransfer()
    drop.items.add(
      new File([Uint8Array.from(atob(base64), (character) => character.charCodeAt(0))], 'dropped.png', {
        type: 'image/png',
      }),
    )
    document.querySelector('form')!.dispatchEvent(new DragEvent('drop', { bubbles: true, dataTransfer: drop }))
  }, imageBytes.toString('base64'))
  await expect(page.getByRole('img', { name: 'dropped.png', exact: true })).toBeVisible()
  await page
    .locator('input[type=file]')
    .setInputFiles({
      name: 'unsafe.svg',
      mimeType: 'image/svg+xml',
      buffer: Buffer.from('<svg onload="window.chatXss=true"/>'),
    })
  await expect(page.getByRole('alert')).toContainText('PNG, JPEG and WebP')
  await expect(page.getByRole('textbox', { name: 'Message', exact: true })).toHaveValue('Keep this image draft')
  await page.getByRole('button', { name: 'Model and reasoning effort', exact: true }).click()
  await page.getByRole('button', { name: /^Model: / }).click()
  await page.getByRole('option', { name: /^Text model/ }).click()
  await page.keyboard.press('Escape')
  await expect(page.getByRole('button', { name: 'Send', exact: true })).toBeDisabled()
  await expect(page.getByRole('alert').last()).toContainText('Choose an image-capable model')
  await expect(page.getByRole('img', { name: 'pasted.png', exact: true })).toBeVisible()
  await page.getByRole('button', { name: 'Model and reasoning effort', exact: true }).click()
  await page.getByRole('button', { name: /^Model: / }).click()
  await page.getByRole('option', { name: /^Console model/ }).click()
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  await expect.poll(async () => (await requests(page)).length).toBe(1)
  expect((await requests(page))[0].body.input).toEqual([
    {
      role: 'user',
      content: [
        { type: 'input_text', text: 'Keep this image draft' },
        { type: 'input_image', image_url: imageData },
        { type: 'input_image', image_url: imageData },
      ],
    },
  ])
  await complete(page, 0, 'Both originals received')
  await page.getByRole('button', { name: 'Model and reasoning effort', exact: true }).click()
  await page.getByRole('button', { name: /^Model: / }).click()
  await page.getByRole('option', { name: /^Text model/ }).click()
  await page.keyboard.press('Escape')
  await page.getByRole('textbox', { name: 'Message', exact: true }).fill('History still includes images')
  await expect(page.getByRole('button', { name: 'Send', exact: true })).toBeDisabled()
  await expect(page.getByRole('button', { name: 'Regenerate', exact: true })).toBeDisabled()
  expect((await requests(page)).length).toBe(1)
})

test('auto-opened thinking stays open until a later text or tool block starts and respects manual toggles', async ({
  page,
}) => {
  await prepareChat(page)
  await page.goto('/projects/default/chat')
  await send(page, 'Reason in public stages', 1)
  const answer = page.getByRole('article', { name: 'Assistant response' })
  const trigger = (id: string) => answer.locator(`[data-activity-id="${id}"]`).getByRole('button')
  const stage = (id: string, index: number, delta: string) =>
    emit(page, 0, {
      type: 'response.reasoning_summary_text.delta',
      item_id: id,
      output_index: index,
      summary_index: 0,
      delta,
    })
  await emit(page, 0, {
    type: 'response.output_item.added',
    output_index: 0,
    item: { type: 'reasoning', id: 'stage-one', summary: [] },
  })
  await stage('stage-one', 0, 'First public stage')
  await expect(trigger('stage-one')).toHaveAccessibleName('Thinking…')
  await expect(trigger('stage-one')).toHaveAttribute('aria-expanded', 'true')
  await emit(page, 0, {
    type: 'response.output_item.done',
    output_index: 0,
    item: { type: 'reasoning', id: 'stage-one', summary: [{ type: 'summary_text', text: 'First public stage' }] },
  })
  await expect(trigger('stage-one')).toHaveAccessibleName('Thinking')
  await expect(trigger('stage-one')).toHaveAttribute('aria-expanded', 'true')
  await emit(page, 0, {
    type: 'response.output_item.added',
    output_index: 1,
    item: { type: 'function_call', id: 'tool-call', name: 'lookup', arguments: '' },
  })
  await expect(trigger('stage-one')).toHaveAttribute('aria-expanded', 'false')

  await stage('stage-two', 2, 'Second public stage')
  await expect(trigger('stage-two')).toHaveAttribute('aria-expanded', 'true')
  await trigger('stage-two').click()
  await stage('stage-two', 2, ' continued')
  await expect(trigger('stage-two')).toHaveAttribute('aria-expanded', 'false')
  await trigger('stage-two').click()
  await emit(page, 0, { type: 'response.output_text.delta', output_index: 3, delta: 'Visible answer' })
  await expect(trigger('stage-two')).toHaveAttribute('aria-expanded', 'false')
  await trigger('stage-two').click()
  await emit(page, 0, { type: 'response.output_text.delta', output_index: 3, delta: ' continues' })
  await expect(trigger('stage-two')).toHaveAttribute('aria-expanded', 'true')

  await stage('stage-three', 4, 'Third public stage')
  await expect(trigger('stage-three')).toHaveAttribute('aria-expanded', 'true')
  await page.evaluate(() => window.consoleStreams.fail(0, 500, 'Synthetic staged failure'))
  await expect(answer.getByRole('alert')).toContainText('Synthetic staged failure')
  await expect(answer.getByRole('button', { name: 'Thinking…', exact: true })).toHaveCount(0)
  await expect(trigger('stage-three')).toHaveAttribute('aria-expanded', 'true')
  await expect(trigger('stage-two')).toHaveAttribute('aria-expanded', 'true')
  await expect(answer.getByText('Third public stage', { exact: true })).toBeVisible()
  await page.reload()
  await expect(trigger('stage-three')).toHaveAttribute('aria-expanded', 'false')
  await trigger('stage-three').click()
  await expect(answer.getByText('Third public stage', { exact: true })).toBeVisible()
})

test('user messages show their time, copy their text and resend an edit in place of later turns', async ({
  page,
  context,
}) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write'])
  await prepareChat(page)
  await page.goto('/projects/default/chat')
  await send(page, 'Original question', 1)
  await complete(page, 0, 'Original answer')
  await send(page, 'Follow-up question', 2)
  await complete(page, 1, 'Follow-up answer')
  const first = page.getByRole('article', { name: 'Your message' }).first()
  await expect(first.locator('time')).toHaveAttribute('datetime', /^\d{4}-\d{2}-\d{2}T/)
  await first.getByRole('button', { name: 'Copy message', exact: true }).click()
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe('Original question')
  await first.getByRole('button', { name: 'Edit message', exact: true }).click()
  const editor = first.getByRole('textbox', { name: 'Edit message', exact: true })
  await expect(editor).toBeFocused()
  await editor.press('Escape')
  await expect(editor).toHaveCount(0)
  await expect(first).toContainText('Original question')
  await first.getByRole('button', { name: 'Edit message', exact: true }).click()
  await editor.fill('Edited question')
  await first.getByRole('button', { name: 'Resend', exact: true }).click()
  await expect.poll(async () => (await requests(page)).length).toBe(3)
  expect((await requests(page))[2].body.input).toEqual([{ role: 'user', content: 'Edited question' }])
  await expect(page.getByRole('article', { name: 'Your message' })).toHaveCount(1)
  await expect(page.getByRole('article', { name: 'Your message' })).toContainText('Edited question')
  await expect(page.getByRole('textbox', { name: 'Edit message', exact: true })).toHaveCount(0)
  await complete(page, 2, 'Edited answer')
  await expect(page.getByRole('article', { name: 'Assistant response' })).toHaveCount(1)
  await page.reload()
  await expect(page.getByRole('article', { name: 'Your message' })).toContainText('Edited question')
  await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('Edited answer')
})

test('shared math and Mermaid preserve incomplete and invalid source without external effects', async ({ page }) => {
  await prepareChat(page)
  const external: string[] = []
  await page.route('**/attack.invalid/**', (route) => {
    external.push(route.request().url())
    return route.abort()
  })
  await page.goto('/projects/default/chat')
  await send(page, 'Render formulas and a flow', 1)
  const answer = page.getByRole('article', { name: 'Assistant response' })
  await emit(page, 0, { type: 'response.output_text.delta', delta: 'Inline $x^2' })
  await expect(answer).toContainText('$x^2')
  await expect(answer.locator('math')).toHaveCount(0)
  await emit(page, 0, {
    type: 'response.output_text.delta',
    delta: '$\n\n$$\\frac{1}{2}$$\n\n\\(y+1\\)\n\n\\[z=2\\]\n\n```mermaid\nflowchart LR\nStart --> Finish\n',
  })
  await expect(answer.locator('math')).toHaveCount(4)
  await expect(answer).toContainText('Start --> Finish')
  await expect(answer.locator('svg').filter({ hasText: 'Finish' })).toHaveCount(0)
  await emit(page, 0, {
    type: 'response.output_text.delta',
    delta:
      '```\n\n$\\invalidmacro{x}$\n\n```mermaid\nnot a valid diagram\n```\n\n```mermaid\nflowchart LR\nclick Start "https://attack.invalid/click"\n```\n\n$\\includegraphics{https://attack.invalid/image}$',
  })
  await expect(answer.locator('svg').filter({ hasText: 'Finish' })).toBeVisible()
  const text =
    'Inline $x^2$\n\n$$\\frac{1}{2}$$\n\n\\(y+1\\)\n\n\\[z=2\\]\n\n```mermaid\nflowchart LR\nStart --> Finish\n```\n\n$\\invalidmacro{x}$\n\n```mermaid\nnot a valid diagram\n```\n\n```mermaid\nflowchart LR\nclick Start "https://attack.invalid/click"\n```\n\n$\\includegraphics{https://attack.invalid/image}$'
  await complete(page, 0, text)
  await expect(answer.locator('.markdown-render-error')).toHaveCount(4)
  await expect(answer).toContainText('\\invalidmacro{x}')
  expect(external).toEqual([])
  expect(await page.evaluate(() => window.chatXss)).toBeUndefined()
  await page.reload()
  await expect(answer.locator('math')).toHaveCount(4)
  await expect(answer.locator('svg').filter({ hasText: 'Finish' })).toBeVisible()
})

test('a failed turn keeps the usage the gateway reported for it', async ({ page }) => {
  await prepareChat(page)
  await page.goto('/projects/default/chat')
  await send(page, 'Fail after spending tokens', 1)
  await emit(
    page,
    0,
    {
      type: 'response.failed',
      response: {
        status: 'failed',
        error: { message: 'Upstream gave up' },
        usage: {
          input_tokens: 20,
          input_tokens_details: { cached_tokens: 5, cache_write_tokens: 2 },
          output_tokens: 3,
        },
      },
    },
    true,
  )
  const answer = page.getByRole('article', { name: 'Assistant response' })
  await expect(answer.getByRole('alert')).toContainText('Upstream gave up')
  for (const usage of ['Input: 13 tokens', 'Output: 3 tokens', 'Cache read: 5 tokens', 'Cache write: 2 tokens']) {
    await expect(answer).toContainText(usage)
  }
  await page.reload()
  await expect(answer).toContainText('Cache write: 2 tokens')
})

test('answer headings keep a visible size hierarchy while thinking stays compact', async ({ page }) => {
  await prepareChat(page)
  await page.goto('/projects/default/chat')
  await send(page, 'Show heading levels', 1)
  const terminal = response('# Level one\n\n## Level two\n\n### Level three\n\n#### Level four\n\nBody text')
  terminal.output.unshift({
    type: 'reasoning',
    id: 'reason',
    summary: [{ type: 'summary_text', text: '# Thinking heading\n\nThinking body' }],
  })
  await emit(page, 0, { type: 'response.completed', response: terminal }, true)
  const answer = page.getByRole('article', { name: 'Assistant response' })
  await expect(answer.getByRole('heading', { name: 'Level four' })).toBeVisible()
  // `#` 语义上仍抬为 h2，页面只保留一个一级标题。
  await expect(answer.getByRole('heading', { name: 'Level one', level: 2 })).toBeVisible()
  await expect(page.getByRole('heading', { level: 1 })).toHaveCount(1)
  const size = (locator: Locator) =>
    locator.evaluate((element) => Number.parseFloat(getComputedStyle(element).fontSize))
  const [one, two, three, four, body] = await Promise.all([
    size(answer.getByRole('heading', { name: 'Level one' })),
    size(answer.getByRole('heading', { name: 'Level two' })),
    size(answer.getByRole('heading', { name: 'Level three' })),
    size(answer.getByRole('heading', { name: 'Level four' })),
    size(answer.getByText('Body text', { exact: true })),
  ])
  expect(one).toBeGreaterThan(two)
  expect(two).toBeGreaterThan(three)
  expect(three).toBeGreaterThan(body)
  expect(four).toBe(body)
  await answer.getByRole('button', { expanded: false }).first().click()
  const thinkingHeading = answer.getByRole('heading', { name: 'Thinking heading' })
  await expect(thinkingHeading).toBeVisible()
  expect(await size(thinkingHeading)).toBe(await size(answer.getByText('Thinking body', { exact: true })))
})

test('streams safely, copies only visible output and persists authoritative responses across refresh', async ({
  page,
  context,
}) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write'])
  await prepareChat(page)
  await page.goto('/projects/default/chat')
  await send(page, 'First persistent question', 1)
  await expect(page.getByRole('article', { name: 'Your message' })).toContainText('First persistent question')
  await emit(page, 0, { type: 'response.output_text.delta', delta: 'Live answer<!-- private unfinished' })
  const answer = page.getByRole('article', { name: 'Assistant response' })
  await expect(answer).toContainText('Live answer')
  await expect(answer).not.toContainText('private unfinished')
  // 用量与操作行只在终态出现，流式期间不展示半成品计量。
  await expect(answer.getByRole('button', { name: /Copy/ })).toHaveCount(0)
  await expect(answer).not.toContainText('console-model')
  const composer = page.getByRole('textbox', { name: 'Message', exact: true })
  // 发送后立即清空并保持可编辑；下一条只能在本轮结束后发送，长草稿在限高内滚动。
  await expect(composer).toHaveValue('')
  await composer.fill(Array.from({ length: 30 }, (_, line) => `Next draft line ${line}`).join('\n'))
  await expect(page.getByRole('button', { name: 'Send', exact: true })).toHaveCount(0)
  const overflow = await composer.evaluate((element) => ({
    height: element.clientHeight,
    scroll: element.scrollHeight,
  }))
  expect(overflow.height).toBeLessThanOrEqual(160)
  expect(overflow.scroll).toBeGreaterThan(overflow.height)
  const text =
    '## Final answer\n\n**Safe**\n\n```ts\nconst result = 42\n```\n<!-- stravia-private-marker -->\n<script>window.chatXss = true</script>'
  const terminal = response(text)
  terminal.usage.input_tokens_details = { cached_tokens: 4, cache_write_tokens: 3 }
  terminal.output.unshift({
    type: 'reasoning',
    id: 'reason',
    summary: [{ type: 'summary_text', text: 'Checked carefully<!-- hidden reasoning -->' }],
  })
  await emit(page, 0, { type: 'response.completed', response: terminal }, true)
  await expect(answer.getByRole('heading', { name: 'Final answer' })).toBeVisible()
  await expect(composer).toHaveValue(/^Next draft line 0\n/)
  await expect(page.getByRole('button', { name: 'Send', exact: true })).toBeEnabled()
  await expect(answer).toContainText('Cache read: 4 tokens')
  await expect(answer).toContainText('Cache write: 3 tokens')
  const [copyBox, modelBox] = await Promise.all([
    answer.getByRole('button', { name: /Copy/ }).boundingBox(),
    answer.getByText('console-model', { exact: true }).boundingBox(),
  ])
  // 计量从操作按钮右侧起排，首行与按钮同高；空间不足时只在计量区内部换行。
  const modelCenter = modelBox!.y + modelBox!.height / 2
  expect(modelCenter).toBeGreaterThan(copyBox!.y)
  expect(modelCenter).toBeLessThan(copyBox!.y + copyBox!.height)
  expect(modelBox!.x).toBeGreaterThan(copyBox!.x + copyBox!.width)
  await expect(answer.locator('pre')).toContainText('const result = 42')
  await expect(answer.getByText('Checked carefully', { exact: true })).not.toBeVisible()
  await answer.getByRole('button', { expanded: false }).first().click()
  await expect(answer.getByText('Checked carefully', { exact: true })).toBeVisible()
  await expect(answer).not.toContainText('hidden reasoning')
  await expect(answer).toContainText('Input: 4 tokens')
  await expect(answer).toContainText('Output: 7 tokens')
  await expect(answer).not.toContainText('stravia-private-marker')
  await expect(page.getByRole('heading', { level: 1 })).toHaveCount(1)
  expect(await page.evaluate(() => window.chatXss)).toBeUndefined()
  await answer.getByRole('button', { name: /Copy/ }).click()
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toContain('Final answer')
  expect(await page.evaluate(() => navigator.clipboard.readText())).not.toContain('stravia-private-marker')
  await page.reload()
  await expect(answer).toContainText('Final answer')
  await expect(answer).toContainText('Input: 4 tokens')
  await send(page, 'Continue the saved conversation', 1)
  const replay = (await requests(page))[0]
  expect(replay.authorization).toBe('Bearer sk-console-test-only')
  expect(replay.body.input).toEqual(expect.arrayContaining(terminal.output))
  await complete(page, 0, 'Continued successfully')
})

test('legacy history preserves reasoning and replay without presenting unconvertible total input', async ({ page }) => {
  await prepareChat(page)
  await page.goto('/api/v1/auth/state')
  const legacyOutput = await page.evaluate(async () => {
    const firstOutput = [
      {
        type: 'reasoning',
        id: 'legacy-reason',
        encrypted_content: 'legacy-opaque',
        summary: [{ type: 'summary_text', text: 'Legacy readable thought' }],
      },
      { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'Legacy first answer' }] },
    ]
    const secondOutput = [
      { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'Legacy second answer' }] },
    ]
    await new Promise<void>((resolve, reject) => {
      const request = indexedDB.open('stravia-console-chat', 1)
      request.onupgradeneeded = () => {
        request.result.createObjectStore('conversations', { keyPath: 'id' })
        request.result.createObjectStore('preferences')
      }
      request.onerror = () => reject(request.error ?? new Error('Legacy history database open failed'))
      request.onsuccess = () => {
        const database = request.result
        const transaction = database.transaction(['conversations', 'preferences'], 'readwrite')
        transaction.objectStore('conversations').put({
          id: 'legacy',
          projectId: 'default',
          title: 'Legacy conversation',
          apiKeyId: 'key-console',
          apiKeyName: 'Console key',
          selectedModelId: 'console-model',
          thinkingSelection: 'default',
          createdAt: '2026-01-01T00:00:00Z',
          updatedAt: '2026-01-01T00:00:00Z',
          messages: [
            { id: 'user-1', role: 'user', text: 'Legacy first question', createdAt: '2026-01-01T00:00:00Z' },
            {
              id: 'answer-1',
              role: 'assistant',
              status: 'completed',
              routeId: 'console-model',
              thinkingLevel: 'default',
              createdAt: '2026-01-01T00:00:00Z',
              outputItems: firstOutput,
              usage: { inputTokens: 99, outputTokens: 7 },
            },
            { id: 'user-2', role: 'user', text: 'Legacy second question', createdAt: '2026-01-01T00:00:00Z' },
            {
              id: 'answer-2',
              role: 'assistant',
              status: 'completed',
              routeId: 'console-model',
              thinkingLevel: 'default',
              createdAt: '2026-01-01T00:00:00Z',
              outputItems: secondOutput,
              usage: { inputTokens: 0, outputTokens: 0 },
            },
          ],
        })
        transaction.objectStore('conversations').put({
          id: 'unassigned',
          title: 'Unassigned history',
          apiKeyId: 'key-console',
          apiKeyName: 'Console key',
          selectedModelId: 'console-model',
          thinkingSelection: 'default',
          createdAt: '2026-01-01T00:00:00Z',
          updatedAt: '2026-01-01T00:00:00Z',
          messages: [
            { id: 'old-user', role: 'user', text: 'Unassigned question', createdAt: '2026-01-01T00:00:00Z' },
            {
              id: 'old-turn',
              role: 'assistant',
              status: 'stopped',
              routeId: 'console-model',
              thinkingLevel: 'default',
              outputItems: [],
              partialText: 'Local checkpoint',
              createdAt: '2026-01-01T00:00:00Z',
            },
          ],
        })
        transaction.objectStore('preferences').put({ apiKeyId: 'key-console', modelId: 'console-model' }, 'selection')
        transaction.oncomplete = () => {
          database.close()
          resolve()
        }
        transaction.onabort = () => {
          database.close()
          reject(transaction.error ?? new Error('Legacy history seed transaction aborted'))
        }
      }
    })
    return { firstOutput, secondOutput }
  })
  await page.goto('/?conversation=unassigned')
  await expect(page.getByRole('heading', { level: 1, name: 'Conversation not found' })).toBeVisible()
  await expect(page.getByRole('textbox', { name: 'Message' })).toHaveCount(0)
  await expect(
    page.getByRole('navigation', { name: 'Primary navigation' }).getByRole('link', { name: 'Legacy conversations' }),
  ).toHaveCount(0)
  await page.goto('/?conversation=legacy')
  await expect(page).toHaveURL(/\/projects\/default\/chat\?conversation=legacy$/)
  await expect(page.getByText('Unassigned history')).toHaveCount(0)
  const answers = page.getByRole('article', { name: 'Assistant response' })
  await expect(answers).toHaveCount(2)
  await expect(answers.first()).toContainText('Legacy first answer')
  await expect(answers.last()).toContainText('Legacy second answer')
  await expect(answers.first()).toContainText('Output: 7 tokens')
  await expect(answers.last()).toContainText('Output: 0 tokens')
  await expect(answers.first()).not.toContainText('Input:')
  await expect(answers.last()).not.toContainText('Input:')
  await answers.first().getByRole('button', { expanded: false }).first().click()
  await expect(answers.first()).toContainText('Legacy readable thought')
  await page.reload()
  await expect(answers.first()).not.toContainText('Input:')
  await send(page, 'Continue legacy history', 1)
  expect((await requests(page))[0].body.input).toEqual([
    { role: 'user', content: 'Legacy first question' },
    ...legacyOutput.firstOutput,
    { role: 'user', content: 'Legacy second question' },
    ...legacyOutput.secondOutput,
    { role: 'user', content: 'Continue legacy history' },
  ])
  await complete(page, 0, 'Continued legacy answer')
  await expect(answers.last()).toContainText('Input: 7 tokens')
  await page.reload()
  await expect(answers.last()).toContainText('Input: 7 tokens')
  await expect(answers.first()).not.toContainText('Input:')
})

test('a long history mounts only nearby messages, opens at the latest and follows a reply only while pinned', async ({
  page,
}) => {
  await prepareChat(page)
  await page.goto('/api/v1/auth/state')
  const turns = 150
  await page.evaluate(async (turns) => {
    const messages = Array.from({ length: turns }, (_, index) => [
      { id: `user-${index + 1}`, role: 'user', text: `Long question ${index + 1}`, createdAt: '2026-01-01T00:00:00Z' },
      {
        id: `answer-${index + 1}`,
        role: 'assistant',
        status: 'completed',
        routeId: 'console-model',
        thinkingLevel: 'default',
        createdAt: '2026-01-01T00:00:00Z',
        outputItems: [
          {
            type: 'message',
            role: 'assistant',
            content: [
              {
                type: 'output_text',
                text: Array.from({ length: 6 }, (_, line) => `Long answer ${index + 1} paragraph ${line + 1}.`).join(
                  '\n\n',
                ),
              },
            ],
          },
        ],
        usage: { inputTokens: 1, outputTokens: 1 },
      },
    ]).flat()
    await new Promise<void>((resolve, reject) => {
      const request = indexedDB.open('stravia-console-chat', 1)
      request.onupgradeneeded = () => {
        request.result.createObjectStore('conversations', { keyPath: 'id' })
        request.result.createObjectStore('preferences')
      }
      request.onerror = () => reject(request.error ?? new Error('History database open failed'))
      request.onsuccess = () => {
        const database = request.result
        const transaction = database.transaction(['conversations', 'preferences'], 'readwrite')
        transaction
          .objectStore('conversations')
          .put({
            id: 'long',
            projectId: 'default',
            title: 'Long conversation',
            apiKeyId: 'key-console',
            apiKeyName: 'Console key',
            selectedModelId: 'console-model',
            thinkingSelection: 'default',
            createdAt: '2026-01-01T00:00:00Z',
            updatedAt: '2026-01-01T00:00:00Z',
            messages,
          })
        transaction.objectStore('preferences').put({ apiKeyId: 'key-console', modelId: 'console-model' }, 'selection')
        transaction.oncomplete = () => {
          database.close()
          resolve()
        }
        transaction.onabort = () => {
          database.close()
          reject(transaction.error ?? new Error('History seed transaction aborted'))
        }
      }
    })
  }, turns)
  await page.goto('/?conversation=long')
  const main = page.getByRole('main')
  const articles = page.getByRole('article')
  const distanceFromBottom = () =>
    main.evaluate((element) => element.scrollHeight - element.clientHeight - element.scrollTop)
  await expect(page.getByText(`Long answer ${turns} paragraph 6.`, { exact: true })).toBeInViewport()
  await expect.poll(distanceFromBottom).toBeLessThanOrEqual(2)
  expect(await articles.count()).toBeLessThan(40)
  await expect(page.getByText('Long question 1', { exact: true })).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Jump to latest', exact: true })).toHaveCount(0)

  await main.evaluate((element) => {
    element.scrollTop = 0
  })
  await expect(page.getByText('Long question 1', { exact: true })).toBeInViewport()
  await expect(page.getByText(`Long answer ${turns} paragraph 6.`, { exact: true })).toHaveCount(0)
  const jump = page.getByRole('button', { name: 'Jump to latest', exact: true })
  await expect(jump).toBeVisible()
  await jump.click()
  await expect(page.getByText(`Long answer ${turns} paragraph 6.`, { exact: true })).toBeInViewport()
  await expect.poll(distanceFromBottom).toBeLessThanOrEqual(2)
  await expect(jump).toHaveCount(0)

  // 贴底时回复一路跟随到最新一行。
  await send(page, 'Follow this reply', 1)
  await emit(page, 0, {
    type: 'response.output_text.delta',
    delta: Array.from({ length: 40 }, (_, index) => `Streamed paragraph ${index + 1}.`).join('\n\n'),
  })
  await expect(page.getByText('Streamed paragraph 40.', { exact: true })).toBeInViewport()
  await expect.poll(distanceFromBottom).toBeLessThanOrEqual(2)

  // 读者向上翻阅后，新内容不再把阅读位置拽回底部。
  await main.hover()
  await page.mouse.wheel(0, -600)
  await expect(jump).toBeVisible()
  const reading = await main.evaluate((element) => element.scrollTop)
  await emit(page, 0, {
    type: 'response.output_text.delta',
    delta: `\n\n${Array.from({ length: 20 }, (_, index) => `More streamed ${index + 1}.`).join('\n\n')}`,
  })
  await expect(page.getByText('More streamed 20.', { exact: true })).toHaveCount(0)
  expect(await main.evaluate((element) => element.scrollTop)).toBeCloseTo(reading, 0)
  await complete(page, 0, 'Done')
})

test('stops live output and refresh interrupts another turn without losing received content', async ({ page }) => {
  await prepareChat(page)
  await page.goto('/projects/default/chat')
  await send(page, 'Stop this turn', 1)
  await emit(page, 0, { type: 'response.output_text.delta', delta: 'Partial retained answer' })
  await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('Partial retained answer')
  await page.getByRole('button', { name: 'Stop', exact: true }).click()
  await expect.poll(async () => (await requests(page))[0].aborted).toBe(true)
  await send(page, 'Interrupted by refresh', 2)
  expect(JSON.stringify((await requests(page))[1].body.input)).toContain('Partial retained answer')
  await emit(page, 1, { type: 'response.output_text.delta', delta: 'Saved before refresh' })
  await expect(page.getByRole('article', { name: 'Assistant response' }).last()).toContainText('Saved before refresh')
  await page.reload()
  await expect(page.getByRole('article', { name: 'Assistant response' }).last()).toContainText('Saved before refresh')
})

test('failure requires manual retry and incomplete output remains available for continuation', async ({ page }) => {
  await prepareChat(page)
  await page.goto('/projects/default/chat')
  await send(page, 'Retry the same request', 1)
  await page.evaluate(() => window.consoleStreams.fail(0, 429, 'Synthetic request limit reached'))
  await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText(
    'Synthetic request limit reached',
  )
  await expect(page.getByRole('button', { name: 'Retry', exact: true })).toBeVisible()
  expect((await requests(page)).length).toBe(1)
  await page.getByRole('button', { name: 'Retry', exact: true }).click()
  await expect.poll(async () => (await requests(page)).length).toBe(2)
  expect((await requests(page))[1].body).toEqual((await requests(page))[0].body)
  await complete(page, 1, 'Truncated useful answer', 'incomplete')
  await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText(/Incomplete/)
  await send(page, 'Continue after truncation', 3)
  expect(JSON.stringify((await requests(page))[2].body.input)).toContain('Truncated useful answer')
  expect(JSON.stringify((await requests(page))[2].body.input)).not.toContain('Synthetic request limit reached')
  await complete(page, 2, 'Continuation')
})

test('switching projects keeps the stream and draft with their original conversation', async ({ page }) => {
  const catalog = await prepareChat(page)
  catalog.keys.push({ ...key, id: 'beta', project_id: 'second', name: 'Beta key', key: 'sk-beta' })
  await page.goto('/projects/default/chat')
  await send(page, 'Alpha private prompt', 1)
  const input = page.getByRole('textbox', { name: 'Message', exact: true })
  await input.fill('Alpha follow-up')
  const switchTo = async (name: string) => {
    await page.getByRole('button', { name: /Switch project:/ }).click()
    await page.getByRole('searchbox', { name: 'Search projects' }).fill(name)
    await page.getByRole('link', { name, exact: true }).click()
  }
  await switchTo('Beta')
  await expect(page).toHaveURL(/\/projects\/second\/chat$/)
  await expect(input).toHaveValue('')
  await expect(
    page.getByRole('navigation', { name: 'Primary navigation' }).locator('[aria-current="page"]'),
  ).toHaveCount(1)
  await expect(page.getByText('Alpha private prompt')).toHaveCount(0)
  expect((await requests(page))[0].aborted).toBe(false)
  await complete(page, 0, 'Only for Alpha')
  await send(page, 'Beta private prompt', 2)
  expect((await requests(page))[1].authorization).toBe('Bearer sk-beta')
  await complete(page, 1, 'Only for Beta')
  await page.getByRole('button', { name: 'Recent conversations' }).click()
  await expect(page.getByRole('menuitem', { name: 'Beta private prompt' })).toBeVisible()
  await expect(page.getByRole('menuitem', { name: 'Alpha private prompt' })).toHaveCount(0)
  await page.getByRole('menuitem', { name: 'View more' }).click()
  await page.getByRole('searchbox', { name: 'Search conversations' }).fill('Alpha')
  await expect(page.getByText('Alpha private prompt')).toHaveCount(0)
  await switchTo('Alpha')
  await expect(page).toHaveURL('/projects/default/chat?view=history')
  await page.getByRole('main').getByRole('link', { name: 'Alpha private prompt' }).click()
  await expect(input).toHaveValue('Alpha follow-up')
  await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('Only for Alpha')
  await expect(page.getByText('Beta private prompt')).toHaveCount(0)
  await page.reload()
  await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('Only for Alpha')
})

test('chat stays above administration while project tasks scroll and remains reachable by page jump', async ({
  page,
}) => {
  await prepareChat(page)
  await page.setViewportSize({ width: 1024, height: 360 })
  await page.goto('/projects/default/models')
  const nav = page.getByRole('navigation', { name: 'Primary navigation' })
  const chat = nav.getByRole('link', { name: 'Chat', exact: true })
  const admin = nav.getByRole('link', { name: 'Global administration' })
  await expect(chat).toBeInViewport()
  const before = (await chat.boundingBox())!
  const adminBox = (await admin.boundingBox())!
  expect(before.y + before.height).toBeLessThanOrEqual(adminBox.y)
  expect(adminBox.y - before.y - before.height).toBeLessThan(before.height)
  const usage = nav.getByRole('link', { name: 'Usage', exact: true })
  await expect(usage).not.toBeInViewport()
  await usage.scrollIntoViewIfNeeded()
  await expect(usage).toBeInViewport()
  expect(await chat.boundingBox()).toEqual(before)
  await nav.getByRole('button', { name: 'Recent conversations' }).click()
  await expect(page.getByRole('menu')).toContainText('No conversations yet')
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: 'Jump to page' }).click()
  await page.getByRole('combobox').fill('Chat')
  await page.getByRole('option', { name: 'Chat', exact: true }).click()
  await expect(page).toHaveURL('/projects/default/chat')
  await expect(chat).toHaveAttribute('aria-current', 'page')
})

test('generation survives route changes and concurrent conversations appear in recent navigation', async ({ page }) => {
  await prepareChat(page)
  await page.goto('/projects/default/chat')
  await send(page, 'Background first conversation', 1)
  const first = page.url()
  await page.getByRole('link', { name: 'Available models', exact: true }).first().click()
  await expect(page).toHaveURL(/\/models/)
  const navigation = page.getByRole('navigation', { name: 'Primary navigation' })
  const history = navigation.getByRole('button', { name: 'Recent conversations' })
  await history.click()
  const recent = page.getByRole('menuitem').filter({ hasText: 'Background first conversation' })
  await expect(recent.getByRole('status')).toHaveAccessibleName('Generating…')
  await emit(page, 0, { type: 'response.output_text.delta', delta: 'Background output' })
  await page.keyboard.press('Escape')
  await navigation.getByRole('link', { name: 'Chat', exact: true }).click()
  await expect(page).toHaveURL(first)
  await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('Background output')
  await navigation.getByRole('link', { name: 'New conversation', exact: true }).click()
  await expect(page).toHaveURL('/projects/default/chat')
  await expect(page.getByRole('article', { name: 'Your message' })).toHaveCount(0)
  await send(page, 'Parallel second conversation', 2)
  await history.click()
  const conversations = page.getByRole('menuitem').filter({ hasText: /first conversation|second conversation/ })
  for (const index of [0, 1, 0]) {
    await emit(page, index, { type: 'response.output_text.delta', delta: `chunk ${index}` })
    await expect(conversations.first()).toContainText('Parallel second conversation')
  }
  await page.screenshot({ path: test.info().outputPath('concurrent-recent.png'), animations: 'disabled' })
  await page.getByRole('menuitem', { name: 'View more' }).click()
  const rows = page
    .getByRole('table')
    .getByRole('link')
    .filter({ hasText: /first conversation|second conversation/ })
  await expect(rows).toHaveText(['Parallel second conversation', 'Background first conversation'])
  await page.screenshot({ path: test.info().outputPath('concurrent-history.png'), animations: 'disabled' })
  await emit(page, 0, { type: 'response.completed', response: response('First finished in background') }, true)
  await expect(rows.first()).toHaveText('Parallel second conversation')
  await emit(page, 1, { type: 'response.completed', response: response('Second finished') }, true)
  await history.click()
  await recent.click()
  await expect(page).toHaveURL(first)
  await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('First finished in background')
  await page.reload()
  await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('First finished in background')
})

test('a response ending in the background cannot steal focus from another conversation', async ({ page }) => {
  await prepareChat(page)
  await page.goto('/projects/default/chat')
  await send(page, 'First turn', 1)
  await page.getByRole('button', { name: 'New conversation', exact: true }).click()
  await expect(page).toHaveURL('/projects/default/chat')
  const message = page.getByRole('textbox', { name: 'Message', exact: true })
  await message.fill('Next conversation draft')
  const recent = page.getByRole('button', { name: 'Recent conversations' })
  await recent.focus()
  await complete(page, 0, 'First answer')
  await expect(recent).toBeFocused()
  await page.keyboard.press('Enter')
  const item = page.getByRole('menuitem', { name: 'First turn' })
  await expect(item).toBeVisible()
  await expect(item.getByRole('status')).toHaveCount(0)
  await page.keyboard.press('Escape')
  await expect(recent).toBeFocused()
  await expect(message).toHaveValue('Next conversation draft')
  await expect(page.getByText('First answer')).toHaveCount(0)
})

test('management session expiry does not interrupt Key-authenticated generation or erase local history', async ({
  page,
}) => {
  await prepareChat(page)
  let expired = false
  await page.route('**/api/v1/auth/state', (route) =>
    route.fulfill({
      json: {
        mode: 'server',
        authenticated: !expired,
        setup_authorized: false,
        username: expired ? null : 'playwright-admin',
      },
    }),
  )
  await page.route('**/api/v1/auth/refresh', (route) =>
    route.fulfill({ status: 401, json: { error: 'Session expired' } }),
  )
  await page.route('**/api/v1/auth/login', async (route) => {
    expired = false
    await route.fulfill({
      json: {
        data: {
          username: 'playwright-admin',
          access_expires_at: Date.now() + 60_000,
          session_expires_at: Date.now() + 3_600_000,
        },
      },
    })
  })
  await page.route('**/api/v1/projects/default/models', async (route) => {
    if (expired) await route.fulfill({ status: 401, json: { error: 'Session expired' } })
    else await route.fallback()
  })
  await page.goto('/projects/default/chat')
  await send(page, 'Survives management login', 1)
  const conversationAddress = page.url()
  expired = true
  await page.getByRole('link', { name: 'Available models', exact: true }).first().click()
  await expect(page).toHaveURL(/\/login/)
  expect((await requests(page))[0].aborted).toBe(false)
  await emit(page, 0, { type: 'response.completed', response: response('Completed while signed out') }, true)
  await page.locator('#admin-username').fill('playwright-admin')
  await page.locator('input[autocomplete="current-password"]').fill('test-only-password')
  await page.locator('button[type="submit"]').click()
  await expect(page).toHaveURL('/projects/default')
  await expect(page.getByRole('heading', { name: 'Alpha', exact: true })).toBeVisible()
  await page.goto(conversationAddress)
  await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('Completed while signed out')
  await page.reload()
  await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('Completed while signed out')
})

test('history searches message content, renames, deletes and confirms exact clear count', async ({ page }) => {
  await prepareChat(page)
  await page.goto('/projects/default/chat')
  for (let index = 0; index < 6; index++) {
    if (index) await page.getByRole('button', { name: 'New conversation', exact: true }).click()
    await send(page, `History title ${index}`, index + 1)
    await complete(page, index, `Unique body needle ${index}`)
  }
  const navigation = page.getByRole('navigation', { name: 'Primary navigation' })
  const chatLink = navigation.getByRole('link', { name: 'Chat', exact: true })
  const history = navigation.getByRole('button', { name: 'Recent conversations' })
  const menu = page.getByRole('menu', { name: 'Recent conversations' })
  const allLink = menu.getByRole('menuitem', { name: 'View more', exact: true })
  const modelsLink = navigation.getByRole('link', { name: 'Available models', exact: true })
  const recentLinks = menu.getByRole('menuitem', { name: /^History title/ })
  const latestLink = menu.getByRole('menuitem', { name: 'History title 5', exact: true })
  const main = page.getByRole('main')
  await expect(chatLink).toHaveAttribute('aria-current', 'page')
  const admin = navigation.getByRole('link', { name: 'Global administration' })
  const chatBox = (await chatLink.boundingBox())!
  const adminBox = (await admin.boundingBox())!
  await chatLink.hover()
  await expect(menu).toBeHidden()
  await history.press('Enter')
  await expect(recentLinks).toHaveText(['History title 5', 'History title 4', 'History title 3'])
  await expect(latestLink).toHaveAttribute('aria-current', 'page')
  await expect(allLink).toBeVisible()
  await expect(chatLink).not.toHaveAttribute('aria-current', 'page')
  expect((await menu.boundingBox())!.x).toBeGreaterThanOrEqual(adminBox.x + adminBox.width)
  expect(await chatLink.boundingBox()).toEqual(chatBox)
  await page.keyboard.press('Escape')
  await expect(history).toBeFocused()
  await expect(chatLink).toHaveAttribute('aria-current', 'page')
  await page.getByRole('button', { name: 'Collapse navigation' }).click()
  await expect(chatLink).toHaveAttribute('aria-current', 'page')
  await modelsLink.click()
  await expect(page).toHaveURL(/\/models$/)
  await history.click()
  await expect(recentLinks).toHaveCount(3)
  await expect(modelsLink).toHaveAttribute('aria-current', 'page')
  await latestLink.click()
  await expect(page).toHaveURL(/\/chat\?conversation=/)
  await expect(main.getByRole('article', { name: 'Your message' })).toContainText('History title 5')
  await expect(menu).toBeHidden()
  await page.getByRole('button', { name: 'Expand navigation' }).click()
  await expect(navigation.locator('[aria-current="page"]')).toHaveCount(1)
  await history.click()
  await allLink.click()
  await expect(page).toHaveURL(/\/chat\?view=history$/)
  await history.click()
  await expect(allLink).toHaveAttribute('aria-current', 'page')
  await expect(chatLink).not.toHaveAttribute('aria-current', 'page')
  await page.keyboard.press('Escape')
  await modelsLink.click()
  await expect(page).toHaveURL(/\/models$/)
  await expect(menu).toBeHidden()
  await expect(modelsLink).toHaveAttribute('aria-current', 'page')
  await expect(navigation.locator('[aria-current="page"]')).toHaveCount(1)
  await history.click()
  await allLink.click()
  await expect(page).toHaveURL(/\/chat\?view=history$/)
  const search = page.getByRole('searchbox', { name: 'Search conversations' })
  await search.fill('needle 3')
  await expect(page.getByRole('main').getByRole('link', { name: 'History title 3', exact: true })).toBeVisible()
  await expect(page.getByRole('main').getByRole('link', { name: 'History title 2', exact: true })).toHaveCount(0)
  await page.getByRole('main').getByRole('button', { name: 'Conversation actions', exact: true }).click()
  await page.getByRole('menuitem', { name: 'Rename', exact: true }).click()
  const rename = page.getByRole('dialog', { name: 'Rename conversation' })
  await expect(rename).not.toContainText('Choose a title')
  await expect(rename.getByRole('textbox', { name: 'Title' })).toBeVisible()
  await rename.getByRole('textbox').fill('Renamed browser conversation')
  await page.setViewportSize({ width: 320, height: 520 })
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(rename.getByRole('textbox')).toHaveValue('Renamed browser conversation')
  await page.setViewportSize({ width: 1280, height: 800 })
  await rename.getByRole('button', { name: /Save|Rename/, exact: true }).click()
  await expect(rename).toHaveCount(0)
  await search.fill('Renamed')
  await expect(page.getByRole('main').getByRole('link', { name: 'Renamed browser conversation' })).toBeVisible()
  await page.getByRole('main').getByRole('button', { name: 'Conversation actions', exact: true }).click()
  await page.getByRole('menuitem', { name: 'Delete', exact: true }).click()
  await page.getByRole('alertdialog').getByRole('button', { name: 'Delete', exact: true }).click()
  await expect(page.getByRole('alertdialog')).toHaveCount(0)
  await search.fill('')
  await openClearAll(page)
  const clear = page.getByRole('alertdialog', { name: 'Clear all conversations?' })
  await expect(clear).toContainText('5')
  await expect(clear).toContainText(/cannot be undone|cannot be recovered|permanent/i)
  await clear.getByRole('button', { name: 'Cancel', exact: true }).click()
  await expect(clear).toHaveCount(0)
  await expect(page.getByRole('main').getByRole('link', { name: /^History title/ })).toHaveCount(5)
  await openClearAll(page)
  await page.getByRole('alertdialog').getByRole('button', { name: 'Clear all conversations', exact: true }).click()
  await expect(page.getByRole('alertdialog')).toHaveCount(0)
  await expect(page.getByRole('main').getByRole('link', { name: 'Start new conversation' })).toBeVisible()
  await page.goto('/projects/default/chat?view=history')
  await page.reload()
  await expect(page.getByRole('main').getByRole('link', { name: 'Start new conversation' })).toBeVisible()
})

test('reassignment during an edit preserves the saved history in its creation project', async ({ page }) => {
  const catalog = await prepareChat(page)
  await page.goto('/projects/default/chat')
  await send(page, 'Original question', 1)
  await complete(page, 0, 'Answer to keep')
  const first = page.getByRole('article', { name: 'Your message' }).first()
  await first.getByRole('button', { name: 'Edit message', exact: true }).click()
  await first.getByRole('textbox', { name: 'Edit message', exact: true }).fill('Unsent replacement')
  catalog.keys = [{ ...key, project_id: 'second' }]
  await first.getByRole('button', { name: 'Resend', exact: true }).click()
  await expect(page.getByRole('button', { name: 'New conversation with another Key' })).toBeVisible()
  expect(await requests(page)).toHaveLength(1)
  await page.reload()
  await expect(first).toContainText('Original question')
  await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('Answer to keep')
})

test('invalidated key makes persisted conversation read-only and offers a fresh identity', async ({ page }) => {
  const catalog = await prepareChat(page)
  await page.goto('/projects/default/chat')
  await send(page, 'Locked key conversation', 1)
  await complete(page, 0, 'Answer remains readable')
  catalog.keys = [
    { ...key, is_enabled: false },
    { ...key, id: 'replacement-key', name: 'Replacement key' },
  ]
  await page.reload()
  await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('Answer remains readable')
  await expect(page.getByRole('textbox', { name: 'Message', exact: true })).toHaveCount(0)
  const address = page.url()
  await page.goto('/projects/default/chat?view=history')
  await expect(page.getByRole('table').getByRole('row').filter({ hasText: 'Locked key conversation' })).toContainText(
    'Read-only',
  )
  await page.getByRole('main').getByRole('button', { name: 'Conversation actions', exact: true }).click()
  await expect(page.getByRole('menuitem', { name: 'Rename', exact: true })).toBeVisible()
  await expect(page.getByRole('menuitem', { name: /Delete/ })).toBeVisible()
  await page.goto(address)
  await page.getByRole('button', { name: 'New conversation with another Key' }).click()
  await expect(page.getByRole('combobox', { name: 'API Key', exact: true })).toContainText('Replacement key')
  await expect(page.getByRole('textbox', { name: 'Message', exact: true })).toBeEditable()
})

for (const configuration of [
  { name: 'missing models', models: [], keys: [key], destination: '/models' },
  { name: 'disabled models', models: [{ ...model, is_enabled: false }], keys: [key], destination: '/models' },
  { name: 'missing keys', models: [model], keys: [], destination: '/api-keys' },
  {
    name: 'unavailable keys',
    models: [model],
    keys: [{ ...key, expires_at: '2000-01-01T00:00:00Z' }],
    destination: '/api-keys',
  },
]) {
  test(`guides ${configuration.name} to configuration instead of accepting input`, async ({ page }) => {
    const catalog = await prepareChat(page)
    Object.assign(catalog, configuration)
    await page.goto('/projects/default/chat')
    await expect(page.getByRole('textbox', { name: 'Message', exact: true })).toHaveCount(0)
    await page.getByRole('main').getByRole('link').filter({ hasNotText: 'All conversations' }).first().click()
    await expect(page).toHaveURL(new RegExp(`${configuration.destination}(?:[?#].*)?$`))
  })
}

test('missing addresses recover and Chinese mobile users can send and stop from the keyboard', async ({ page }) => {
  await prepareChat(page)
  await page.goto('/projects/default/chat?conversation=not-in-this-browser')
  await expect(page.getByRole('heading', { name: 'Conversation not found' })).toBeVisible()
  await page.getByRole('button', { name: 'Start new conversation' }).click()
  await page.getByRole('button', { name: 'Personal menu' }).click()
  await page.getByRole('menuitem', { name: 'Personal settings', exact: true }).click()
  await page.locator('#interface-language').getByRole('radio', { name: '简体中文', exact: true }).click()
  await page.goto('/projects/default/chat')
  await page.setViewportSize({ width: 390, height: 844 })
  await expect(page.locator('html')).toHaveAttribute('lang', 'zh-CN')
  const composer = page.getByRole('textbox', { name: '消息', exact: true })
  await composer.focus()
  await page.keyboard.type('Keyboard mobile question')
  await page.getByRole('button', { name: '发送', exact: true }).focus()
  await page.keyboard.press('Enter')
  await expect.poll(async () => (await requests(page)).length).toBe(1)
  await emit(page, 0, { type: 'response.output_text.delta', delta: '移动端回答' })
  await expect(page.getByRole('article', { name: '助手回答' })).toContainText('移动端回答')
  await page.getByRole('button', { name: '停止', exact: true }).focus()
  await page.keyboard.press('Enter')
  await expect.poll(async () => (await requests(page))[0].aborted).toBe(true)
  await page.getByRole('button', { name: /Open navigation|打开导航/ }).click()
  const navigation = page.getByRole('dialog')
  const history = navigation.getByRole('button', { name: '最近对话' })
  await history.click()
  const recent = page.getByRole('menuitem', { name: 'Keyboard mobile question' })
  await expect(recent).toBeVisible()
  expect((await recent.boundingBox())!.y).toBeLessThan((await history.boundingBox())!.y)
  await page.keyboard.press('Escape')
  await expect(history).toBeFocused()
  await navigation.getByRole('link', { name: '新对话', exact: true }).click()
  await expect(navigation).toHaveCount(0)
  await expect(page).toHaveURL('/projects/default/chat')
  await page.getByRole('button', { name: '打开导航' }).click()
  await history.click()
  await recent.click()
  await expect(navigation).toHaveCount(0)
  await expect(page.getByRole('article', { name: '你的消息' })).toContainText('Keyboard mobile question')
})

test('keyboard selection determines the identity, model and reasoning used for a turn', async ({ page }) => {
  const catalog = await prepareChat(page)
  catalog.keys = [
    key,
    { ...key, id: 'key-second', name: 'Second key', key: 'sk-second-only', allow_all_models: true, model_ids: [] },
  ]
  catalog.models = [
    model,
    { ...model, id: 'second-model', model_id: 'second-model', display_name: 'Second model' },
    { ...model, id: 'image-model', model_id: 'image-model', display_name: 'Image model', purpose: 'image_generation' },
    { ...model, id: 'search-model', model_id: 'search-model', display_name: 'Search model', purpose: 'web_search' },
  ]
  await page.goto('/projects/default/chat')
  const keySelector = page.getByRole('combobox', { name: 'API Key', exact: true })
  await expect(keySelector).toContainText('Choose an API Key')
  await keySelector.focus()
  await page.keyboard.press('Enter')
  await page.keyboard.press('End')
  await page.keyboard.press('Enter')
  await expect(keySelector).toContainText('Second key')
  const picker = page.getByRole('button', { name: 'Model and reasoning effort', exact: true })
  await picker.focus()
  await page.keyboard.press('Enter')
  // 两个候选且无记忆时直接打开模型列表；键盘选中后回到强度层并聚焦模型名。
  await page.keyboard.press('End')
  await page.keyboard.press('Enter')
  await expect(page.getByRole('button', { name: 'Model: Second model', exact: true })).toBeFocused()
  const effort = page.getByRole('slider', { name: 'Reasoning effort', exact: true })
  await expect(effort).toHaveAttribute('aria-valuetext', 'Default')
  await effort.focus()
  await page.keyboard.press('End')
  await expect(effort).toHaveAttribute('aria-valuetext', 'High')
  await page.keyboard.press('Escape')
  await expect(picker).toHaveText(/Second model\s*High/)
  await page.getByRole('textbox', { name: 'Message', exact: true }).focus()
  await page.keyboard.type('Selected with keyboard')
  await page.keyboard.press('Enter')
  await expect.poll(async () => (await requests(page)).length).toBe(1)
  const request = (await requests(page))[0]
  expect(request.authorization).toBe('Bearer sk-second-only')
  expect(request.body.model).toBe('second-model')
  expect(request.body.reasoning).toEqual({ summary: 'auto', effort: 'high' })
  await page.getByRole('button', { name: 'Stop', exact: true }).focus()
  await page.keyboard.press('Enter')
  await expect.poll(async () => (await requests(page))[0].aborted).toBe(true)
  await page.getByRole('button', { name: 'New conversation', exact: true }).focus()
  await page.keyboard.press('Enter')
  await expect(page).toHaveURL(/\/chat$/)
  await page.getByRole('button', { name: 'Recent conversations' }).press('Enter')
  await expect(page.getByRole('menuitem', { name: 'Selected with keyboard', exact: true })).toBeFocused()
  await page.keyboard.press('Enter')
  await expect(page.getByRole('article', { name: 'Your message' })).toContainText('Selected with keyboard')
})

test('request timer runs before output and freezes per turn; Enter sends and Control+Enter inserts a newline', async ({
  page,
}) => {
  // install() starts a running clock; pause before navigation so real wall-clock time cannot cross a 1s boundary.
  await page.clock.install({ time: new Date('2025-12-31T23:59:59Z') })
  await page.clock.pauseAt(new Date('2026-01-01T00:00:00Z'))
  await prepareChat(page)
  await page.goto('/projects/default/chat')
  const input = page.getByRole('textbox', { name: 'Message', exact: true })
  await input.fill('First line')
  await input.press('Control+Enter')
  await expect(input).toHaveValue('First line\n')
  await input.press('a')
  await expect(input).toHaveValue('First line\na')
  expect(await requests(page)).toHaveLength(0)
  await input.dispatchEvent('keydown', { key: 'Enter', isComposing: true })
  expect(await requests(page)).toHaveLength(0)
  await input.press('Enter')
  await expect.poll(async () => (await requests(page)).length).toBe(1)
  expect((await requests(page))[0].body.input).toEqual([{ role: 'user', content: 'First line\na' }])
  const answers = page.getByRole('article', { name: 'Assistant response', exact: true })
  await expect(answers.first().getByRole('timer')).toHaveText('0s')
  await page.clock.fastForward(15_000)
  await expect(answers.first().getByRole('timer')).toHaveText('15s')
  await expect(answers.first()).toContainText('Processed')
  await input.fill('Next question')
  await input.press('Enter')
  expect(await requests(page)).toHaveLength(1)
  await page.getByRole('button', { name: 'Stop', exact: true }).click()
  await expect(answers.first()).toContainText('Cancelled')
  await page.clock.fastForward(5000)
  await expect(answers.first().getByRole('timer')).toHaveText('15s')
  await input.press('Enter')
  await expect.poll(async () => (await requests(page)).length).toBe(2)
  await page.clock.fastForward(3000)
  await complete(page, 1, 'Completed answer')
  await expect(answers.last().getByRole('timer')).toHaveText('3s')
  await expect(answers.last().getByRole('status')).toHaveText('Completed')
  await page.clock.fastForward(10_000)
  await expect(answers.last().getByRole('timer')).toHaveText('3s')
  await page.reload()
  await expect(answers.first().getByRole('timer')).toHaveText('15s')
  await expect(answers.last().getByRole('timer')).toHaveText('3s')
  await page.getByRole('button', { name: 'Edit message', exact: true }).first().click()
  const editor = page.locator('#chat-edit-message')
  await editor.fill('Edited')
  await editor.press('Control+Enter')
  await expect(editor).toHaveValue('Edited\n')
  expect(await requests(page)).toHaveLength(0)
  await editor.press('a')
  await editor.press('Enter')
  await expect.poll(async () => (await requests(page)).length).toBe(1)
  expect((await requests(page))[0].body.input).toEqual([{ role: 'user', content: 'Edited\na' }])
  await complete(page, 0, 'Edited answer')
})

test.describe('UTC expiry boundaries', () => {
  test.use({ timezoneId: 'Asia/Shanghai' })
  test('idle conversation becomes read-only at its Key expiry boundary', async ({ page }) => {
    await page.clock.install({ time: new Date('2026-01-01T00:00:00Z') })
    const catalog = await prepareChat(page)
    catalog.keys = [{ ...key, expires_at: '2026-01-01 00:00:10' }]
    await page.goto('/projects/default/chat')
    await send(page, 'Before expiry', 1)
    await complete(page, 0, 'Preserved answer')
    await page.clock.fastForward(11_000)
    await expect(page.getByRole('textbox', { name: 'Message', exact: true })).toHaveCount(0)
    await expect(page.getByRole('button', { name: 'New conversation with another Key' })).toBeVisible()
    await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('Preserved answer')
  })
})

test('removed failed model offers regeneration with its available replacement', async ({ page }) => {
  const catalog = await prepareChat(page)
  await page.goto('/projects/default/chat')
  await send(page, 'Original model question', 1)
  catalog.models = [
    { ...model, id: 'replacement-model', model_id: 'replacement-model', display_name: 'Replacement model' },
  ]
  catalog.keys = [{ ...key, model_ids: ['replacement-model'] }]
  await emit(page, 0, { type: 'error', error: { code: 'STRAVIA_NOT_FOUND', message: 'Model was removed' } }, true)
  await expect(page.getByRole('button', { name: 'Retry', exact: true })).toBeDisabled()
  await expect(page.getByRole('alert')).toContainText(/regenerate/)
  await page.getByRole('button', { name: 'Regenerate', exact: true }).click()
  await expect.poll(async () => (await requests(page)).length).toBe(2)
  expect((await requests(page))[1].body.model).toBe('replacement-model')
  await complete(page, 1, 'Replacement answer')
})

test('history directory errors remain distinct from a deleted Key', async ({ page }) => {
  await prepareChat(page)
  await page.goto('/projects/default/chat')
  await send(page, 'Readable despite directory error', 1)
  await complete(page, 0, 'Persisted readable answer')
  let unavailable = true
  await page.route('**/api/v1/api-keys?project_id=default', async (route) => {
    if (unavailable) await route.fulfill({ status: 500, json: { error: 'Key directory unavailable' } })
    else await route.fallback()
  })
  await page.goto('/projects/default/chat?view=history')
  await page.reload()
  await expect(page.getByRole('alert')).toContainText('Key directory unavailable')
  await expect(page.getByRole('main')).not.toContainText('Read-only')
  await expect(
    page.getByRole('main').getByRole('link', { name: 'Readable despite directory error', exact: true }),
  ).toBeVisible()
  unavailable = false
  await page.getByRole('button', { name: 'Refresh configuration', exact: true }).click()
  await expect(page.getByRole('alert')).toHaveCount(0)
})

test('failed IndexedDB clear keeps history and the confirmation retryable', async ({ page }) => {
  await prepareChat(page)
  await page.goto('/projects/default/chat')
  await send(page, 'Keep until clear succeeds', 1)
  await complete(page, 0, 'Saved answer')
  await page.goto('/projects/default/chat?view=history')
  await page.evaluate(() => {
    const remove = Object.getOwnPropertyDescriptor(IDBObjectStore.prototype, 'delete')!
      .value as IDBObjectStore['delete']
    IDBObjectStore.prototype.delete = function (id) {
      if (this.name === 'conversations') {
        IDBObjectStore.prototype.delete = remove
        throw new DOMException('Local deletion unavailable', 'UnknownError')
      }
      return remove.call(this, id)
    }
  })
  await openClearAll(page)
  const confirmation = page.getByRole('alertdialog')
  await confirmation.getByRole('button', { name: 'Clear all conversations', exact: true }).click()
  await expect(confirmation.getByRole('alert')).toContainText('Local deletion unavailable')
  await expect(
    page.getByRole('main').getByRole('link', { name: 'Keep until clear succeeds', exact: true }),
  ).toBeVisible()
  await confirmation.getByRole('button', { name: 'Clear all conversations', exact: true }).click()
  await expect(confirmation).toHaveCount(0)
  await page.reload()
  await expect(page.getByRole('main').getByRole('link', { name: 'Start new conversation', exact: true })).toBeVisible()
})

async function seedHistory(page: Page, count: number) {
  await page.goto('/api/v1/auth/state')
  await page.evaluate(async (total) => {
    await new Promise<void>((resolve, reject) => {
      const request = indexedDB.open('stravia-console-chat', 1)
      request.onupgradeneeded = () => {
        request.result.createObjectStore('conversations', { keyPath: 'id' })
        request.result.createObjectStore('preferences')
      }
      request.onerror = () => reject(request.error ?? new Error('History database open failed'))
      request.onsuccess = () => {
        const database = request.result
        const transaction = database.transaction(['conversations', 'preferences'], 'readwrite')
        for (let index = 0; index < total; index++) {
          const label = String(index).padStart(2, '0')
          const stamp = new Date(Date.UTC(2026, 0, 1, 0, index)).toISOString()
          transaction.objectStore('conversations').put({
            id: `seed-${label}`,
            projectId: 'default',
            title: `Seeded conversation ${label}`,
            apiKeyId: 'key-console',
            apiKeyName: 'Console key',
            selectedModelId: 'console-model',
            thinkingSelection: 'default',
            createdAt: stamp,
            updatedAt: stamp,
            messages: [
              { id: `u-${label}`, role: 'user', text: `Question ${label}`, createdAt: stamp },
              {
                id: `a-${label}`,
                role: 'assistant',
                status: 'completed',
                routeId: 'console-model',
                thinkingLevel: 'default',
                createdAt: stamp,
                outputItems: [
                  { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: `Answer ${label}` }] },
                ],
              },
            ],
          })
        }
        transaction.objectStore('preferences').put({ apiKeyId: 'key-console', modelId: 'console-model' }, 'selection')
        transaction.oncomplete = () => {
          database.close()
          resolve()
        }
        transaction.onabort = () => {
          database.close()
          reject(transaction.error ?? new Error('History seed transaction aborted'))
        }
      }
    })
  }, count)
}

test('long history scrolls inside the table, keeps the last row and its actions reachable, and uses the 1920px workspace', async ({
  page,
}) => {
  await prepareChat(page)
  await seedHistory(page, 40)
  await page.setViewportSize({ width: 1440, height: 700 })
  await page.goto('/projects/default/chat?view=history')
  const viewport = page.locator('[data-slot="data-table-viewport"] [data-scroll-area-viewport]')
  await expect(viewport).toBeVisible()
  await expect(page.getByRole('row')).toHaveCount(41)
  expect(await viewport.evaluate((element) => element.scrollHeight > element.clientHeight)).toBe(true)
  const main = page.getByRole('main')
  expect(await main.evaluate((element) => element.scrollHeight - element.clientHeight)).toBeLessThanOrEqual(1)
  const lastRow = page.getByRole('row').last()
  await viewport.evaluate((element) => element.scrollTo({ top: element.scrollHeight }))
  await expect(lastRow).toBeInViewport()
  await lastRow.getByRole('button', { name: 'Conversation actions', exact: true }).click()
  await expect(page.getByRole('menuitem', { name: 'Rename', exact: true })).toBeInViewport()
  await page.keyboard.press('Escape')

  await page.setViewportSize({ width: 2560, height: 1440 })
  const container = main.locator('> div')
  await expect.poll(async () => Math.round((await container.boundingBox())!.width)).toBe(1920)
  const table = page.locator('[data-slot="data-table"]')
  await expect.poll(async () => Math.round((await table.boundingBox())!.width)).toBe(1920)
  const headings = page.getByRole('main').getByRole('heading', { level: 1 })
  await expect(headings).toHaveCount(1)
  const [titleBox, newBox] = await Promise.all([
    page.getByRole('main').getByRole('link', { name: 'New conversation', exact: true }).boundingBox(),
    page.getByRole('main').getByRole('button', { name: 'More actions', exact: true }).boundingBox(),
  ])
  expect(newBox!.x + newBox!.width).toBeLessThanOrEqual(titleBox!.x + titleBox!.width + 400)
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
})

test('a short history keeps natural row height and column widths stay semantic', async ({ page }) => {
  await prepareChat(page)
  await seedHistory(page, 3)
  await page.evaluate(() =>
    localStorage.setItem(
      'stravia:conversations:table-v1',
      JSON.stringify({ version: 1, state: { sorting: [{ id: 'title', desc: false }] } }),
    ),
  )
  await page.setViewportSize({ width: 2560, height: 1440 })
  await page.goto('/projects/default/chat?view=history')
  const viewport = page.locator('[data-slot="data-table-viewport"] [data-scroll-area-viewport]')
  await expect(viewport).toBeVisible()
  expect((await viewport.boundingBox())!.height).toBeLessThan(300)
  const rows = page.getByRole('row')
  await expect(rows.nth(1)).toContainText('Seeded conversation 02')
  await expect(page.locator('th[aria-sort]')).toHaveCount(0)
  const heights = await Promise.all((await rows.all()).slice(1).map(async (row) => (await row.boundingBox())!.height))
  for (const height of heights) expect(height).toBeLessThan(90)
  const title = page.getByRole('columnheader', { name: 'Title' })
  const count = page.getByRole('columnheader', { name: 'Messages' })
  const [titleBox, countBox] = await Promise.all([title.boundingBox(), count.boundingBox()])
  expect(titleBox!.width).toBeGreaterThan(countBox!.width * 4)
  await expect(page.getByRole('main')).not.toContainText('Rename conversation')
})

for (const width of [390, 320]) {
  test(`narrow history: search, row menu and conversation stay usable at ${width}px`, async ({ page }) => {
    await prepareChat(page)
    await seedHistory(page, 12)
    await page.setViewportSize({ width, height: 800 })
    await page.goto('/projects/default/chat?view=history')
    const main = page.getByRole('main')
    const search = page.getByRole('searchbox', { name: 'Search conversations' })
    await search.fill('Question 07')
    const link = main.getByRole('link', { name: 'Seeded conversation 07', exact: true })
    await expect(link).toBeVisible()
    await expect(main.getByRole('link', { name: 'Seeded conversation 06', exact: true })).toHaveCount(0)
    const row = main.locator('article', { hasText: 'Seeded conversation 07' })
    for (const label of ['API Key', 'Model', 'Messages', 'Last input'])
      await expect(row.getByText(label, { exact: true })).toBeVisible()
    const menu = row.getByRole('button', { name: 'Conversation actions', exact: true })
    const [linkBox, menuBox, rowBox] = await Promise.all([link.boundingBox(), menu.boundingBox(), row.boundingBox()])
    // 菜单与标题首行对齐，位于右侧，不独占末行。
    expect(menuBox!.y).toBeLessThan(linkBox!.y + linkBox!.height)
    expect(menuBox!.x).toBeGreaterThan(linkBox!.x + 20)
    expect(menuBox!.y + menuBox!.height).toBeLessThan(rowBox!.y + rowBox!.height - 40)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
    await menu.click()
    await expect(page.getByRole('menuitem', { name: 'Rename', exact: true })).toBeInViewport()
    await expect(page.getByRole('menuitem', { name: 'Delete', exact: true })).toBeInViewport()
    await page.keyboard.press('Escape')
    await link.click()
    await expect(page).toHaveURL(/\/chat\?conversation=seed-07$/)
    await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('Answer 07')
  })
}

test('clear all lives in the More menu and confirms the exact count even while a search filters the list', async ({
  page,
}) => {
  await prepareChat(page)
  await seedHistory(page, 12)
  await page.goto('/projects/default/chat?view=history')
  const main = page.getByRole('main')
  await expect(main.getByRole('button', { name: 'Clear all conversations', exact: true })).toHaveCount(0)
  await page.getByRole('searchbox', { name: 'Search conversations' }).fill('Question 03')
  await expect(main.getByRole('link', { name: /^Seeded conversation/ })).toHaveCount(1)
  await openClearAll(page)
  const clear = page.getByRole('alertdialog', { name: 'Clear all conversations?' })
  await expect(clear).toContainText('All 12 conversations')
  await clear.getByRole('button', { name: 'Cancel', exact: true }).click()
  await page.getByRole('searchbox', { name: 'Search conversations' }).fill('')
  await expect(main.getByRole('link', { name: /^Seeded conversation/ })).toHaveCount(12)
  await expect(main.getByText('History stays in this browser; clearing site data deletes it.')).toBeVisible()
})
