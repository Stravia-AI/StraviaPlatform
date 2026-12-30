import { readFile } from 'node:fs/promises'
import { expect, test, type Page } from '@playwright/test'
import type { ApiKey as Preview, Route } from '../src/lib/types'
import { installDesktop, prepareApp, projectCapabilitiesFixture } from './prepare-app'

type ApiKey = Omit<Preview, 'key_preview'> & { key: string }
const model: Route = {
  id: 'route-one',
  model_id: 'upstream-exact',
  display_name: 'My model',
  balance: 'traffic_equalization',
  purpose: 'inference',
  web_search_bound: false,
  target_provider: 'provider-one',
  target_model: 'upstream-exact',
  is_enabled: true,
  created_at: '2026-01-01T00:00:00Z',
  supported_thinking_levels: [],
  supports_remote_compaction: false,
  targets: [],
}
function key(id: string, overrides: Partial<ApiKey> = {}): ApiKey {
  return {
    id,
    name: id,
    key: `sk-isolated-${id}`,
    rpm_limit: null,
    is_enabled: true,
    project_id: 'default',
    transparent_injection_enabled: false,
    history_recall_enabled: false,
    expires_at: null,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
    ...overrides,
  }
}
async function setup(page: Page, keys: ApiKey[]): Promise<void> {
  await prepareApp(page)
  const projects = [
    { id: 'default', name: 'Default', is_enabled: true, allow_all_models: true, model_ids: [] },
    { id: 'search', name: 'Search only', is_enabled: true, allow_all_models: false, model_ids: ['search-route'] },
    { id: 'limited', name: 'Inference only', is_enabled: true, allow_all_models: false, model_ids: [model.id] },
    { id: 'closed', name: 'Closed', is_enabled: false, allow_all_models: true, model_ids: [] },
  ]
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: projects, total: projects.length } } }),
  )
  for (const project of projects) {
    await page.route('**/api/v1/projects/' + project.id, (route) => route.fulfill({ json: { data: project } }))
    await page.route('**/api/v1/api-keys?project_id=' + project.id + '**', (route) => {
      const items = keys.filter((key) => key.project_id === project.id)
      return route.fulfill({
        json: {
          data: {
            items: items.map((item) => ({ ...item, key: undefined, key_preview: '••••••••' })),
            total: items.length,
          },
        },
      })
    })
  }
  await page.route('**/api/v1/api-keys/*/reveal?**', (route) => {
    const url = new URL(route.request().url())
    const selected = keys.find(
      (k) =>
        k.id === decodeURIComponent(url.pathname.split('/')[4]) && k.project_id === url.searchParams.get('project_id'),
    )
    return route.fulfill({ json: { data: { key: selected?.key } } })
  })
  const searchRoute = { ...model, id: 'search-route', model_id: 'search-only', purpose: 'web_search' } satisfies Route
  await page.route('**/api/v1/projects/*/models', (route) => route.fulfill({ json: { data: [model, searchRoute] } }))
  await page.route('**/api/v1/connect-clients/omp-options', (route) =>
    route.fulfill({
      json: { data: { models: ompModels, imageGeneration: 'disabled', imageModelCount: 0, webSearch: 'disabled' } },
    }),
  )
  await page.route('**/api/v1/connect-clients/preview', (route) =>
    route.fulfill({
      json: { data: { paths: [], preview: '[model_providers.stravia]\nbase_url = "http://localhost/v1"' } },
    }),
  )
}

test('Connect plans image input from each key’s transparent injection switch', async ({ page }) => {
  await setup(page, [
    key('Media', { transparent_injection_enabled: true }),
    key('Other', { transparent_injection_enabled: true }),
    key('Disabled', { transparent_injection_enabled: false }),
  ])
  const planned: { apiKey: string; transparentImageInputEnabled: boolean }[] = []
  await page.route('**/api/v1/connect-clients/preview', (route) => {
    planned.push(route.request().postDataJSON())
    return route.fulfill({ json: { data: { paths: [], preview: 'configuration' } } })
  })
  await page.goto('/projects/default/connect')
  for (const [name, expected] of [
    ['Media', true],
    ['Other', true],
    ['Disabled', false],
  ] as const) {
    await page.locator('#cli-key').click()
    await page.getByRole('option', { name: new RegExp(name) }).click()
    await expect
      .poll(() => planned.at(-1))
      .toMatchObject({
        apiKey: `sk-isolated-${name}`,
        transparentImageInputEnabled: expected,
        models: [expect.objectContaining({ modelId: model.model_id, purpose: 'inference' })],
      })
  }
})

test('Connect selects the sole eligible key, excluding disabled, expired and inaccessible credentials', async ({
  page,
}) => {
  await setup(page, [
    key('Disabled', { is_enabled: false }),
    key('Expired', { expires_at: '2000-01-01T00:00:00Z' }),
    key('Restricted', { project_id: 'limited' }),
    key('Personal'),
  ])
  await page.goto('/projects/default/connect')
  await expect(page.locator('#cli-key')).toContainText('Personal')
  await page.locator('#cli-key').click()
  await expect(page.getByRole('option', { name: /Personal/ })).toBeVisible()
  for (const name of ['Disabled', 'Expired', 'Restricted']) {
    await expect(page.getByRole('option', { name: new RegExp(name) })).toHaveCount(0)
  }
  await page.keyboard.press('Escape')
  await expect(page.getByRole('button', { name: 'Copy configuration', exact: true })).toBeEnabled()
  await expect(page.getByRole('button', { name: 'Write configuration', exact: true })).toHaveCount(0)
})

async function openOmp(page: Page, projectId = 'default'): Promise<void> {
  await page.goto('/projects/' + projectId + '/connect')
  await selectOmp(page)
}

async function selectOmp(page: Page): Promise<void> {
  await page.locator('#cli-tool').click()
  await page.getByRole('option', { name: 'OMP', exact: true }).click()
}

const ompModels = [
  { modelId: 'Chat', displayName: 'Twin' },
  { modelId: 'chat', displayName: 'Twin' },
]

async function downloadOmpFile(page: Page, filename: string): Promise<string> {
  const pending = page.waitForEvent('download')
  await page.getByRole('button', { name: 'Download ' + filename, exact: true }).click()
  const download = await pending
  expect(download.suggestedFilename()).toBe(filename)
  return readFile(await download.path(), 'utf8')
}

test('OMP offers the selected project’s chat models and separate portable files without making paid calls', async ({
  page,
}) => {
  await setup(page, [key('Personal'), key('Unavailable', { project_id: 'closed' })])
  const unexpected: string[] = []
  page.on('request', (request) => {
    const { pathname } = new URL(request.url())
    if (
      pathname.startsWith('/v1/') ||
      (pathname.startsWith('/api/') &&
        request.method() !== 'GET' &&
        !['/api/v1/connect-clients/preview', '/api/v1/connect-clients/omp-options', '/api/v1/updates/check'].includes(
          pathname,
        ))
    ) {
      unexpected.push(pathname)
    }
  })
  await page.route('**/api/v1/connect-clients/omp-options', (route) =>
    route.fulfill({
      json: { data: { models: ompModels, imageGeneration: 'available', imageModelCount: 2, webSearch: 'available' } },
    }),
  )
  const extension = 'portable extension'
  const config = '{"apiKey":"sk-isolated-Personal"}'
  await page.route('**/api/v1/connect-clients/preview', (route) => {
    const { tool, omp } = route.request().postDataJSON()
    if (tool !== 'omp') return route.fallback()
    const downloads = [
      { path: '~/.omp/agent/extensions/stravia.js', content: extension },
      { path: '~/.omp/agent/stravia.json', content: config },
    ]
    return route.fulfill({
      json: {
        data: {
          paths: downloads.map((file) => file.path),
          preview: `# ~/.omp/agent/stravia.json\n${JSON.stringify(omp)}\n\n# ~/.omp/agent/extensions/stravia.js\n${extension}`,
          downloads,
        },
      },
    })
  })
  await openOmp(page)
  await expect(page.locator('#cli-key')).toContainText('Personal')
  const preview = page.locator('pre.route-code-plane').first()
  await expect(preview).toHaveText('{"webSearch":false,"imageGeneration":false}')
  await expect(page.getByRole('switch', { name: 'Update extension only' })).toHaveCount(0)
  await expect(page.getByPlaceholder('Use omp settings')).toBeVisible()
  const search = page.getByRole('switch', { name: 'Stravia web search' })
  const image = page.getByRole('switch', { name: 'Stravia image generation' })
  await expect(search).not.toBeChecked()
  await expect(image).not.toBeChecked()
  await expect(page.getByText('2 available')).toBeVisible()
  await page.getByText('Migrate settings or update the extension only').click()
  await expect(page.getByText(/providers.stravia/)).toBeVisible()
  await page.getByText('View extension source stravia.js').click()
  await expect(page.locator('pre.route-code-plane').nth(1)).toHaveText(extension)
  expect(await downloadOmpFile(page, 'stravia.js')).toBe(extension)
  expect(await downloadOmpFile(page, 'stravia.json')).toBe(config)
  await page.getByLabel('Preferred compaction model', { exact: true }).click()
  await expect(page.getByRole('option', { name: /My model/ })).toHaveCount(0)
  await expect(page.getByRole('option', { name: /Twin.*Chat/ })).toBeVisible()
  await page.getByRole('option', { name: /Twin.*chat/ }).click()
  await expect(preview).toContainText('"compactionModel":"chat"')
  await expect(page.getByText(/remote compaction/)).toBeVisible()
  await expect(page.getByText(/other candidates/)).toBeVisible()
  await search.click()
  await image.click()
  await expect(preview).toContainText('"webSearch":true')
  await expect(preview).toContainText('"imageGeneration":true')
  expect(unexpected).toEqual(['/api/v1/api-keys/Personal/reveal'])
})

test('OMP allows either tool alone with no chat access and refuses an empty setup', async ({ page }) => {
  await setup(page, [
    key('Tools', { project_id: 'search' }),
    key('Expired', { project_id: 'search', expires_at: '2000-01-01T00:00:00Z' }),
  ])
  await page.route('**/api/v1/projects/search/models', (route) => route.fulfill({ json: { data: [] } }))
  await page.route('**/api/v1/connect-clients/omp-options', (route) =>
    route.fulfill({
      json: { data: { models: [], imageGeneration: 'available', imageModelCount: 1, webSearch: 'available' } },
    }),
  )
  const plans: unknown[] = []
  await page.route('**/api/v1/connect-clients/preview', (route) => {
    const input = route.request().postDataJSON()
    plans.push(input)
    return route.fulfill({ json: { data: { paths: [], preview: JSON.stringify(input.omp) } } })
  })
  await openOmp(page, 'search')
  const empty = page.getByText('Connect at least one tool', { exact: true })
  await expect(empty).toBeVisible()
  await expect(page.getByLabel('Preferred compaction model', { exact: true })).toBeDisabled()
  expect(plans).toEqual([])
  const search = page.getByRole('switch', { name: 'Stravia web search' })
  const image = page.getByRole('switch', { name: 'Stravia image generation' })
  await search.click()
  await expect(page.locator('pre')).toHaveText('{"webSearch":true,"imageGeneration":false}')
  expect(plans.at(-1)).toMatchObject({
    apiKey: 'sk-isolated-Tools',
    models: [],
    omp: { webSearch: true, imageGeneration: false },
  })
  await search.click()
  await expect(empty).toBeVisible()
  await image.click()
  await expect(page.locator('pre')).toContainText('"imageGeneration":true')
  await expect(search).not.toBeChecked()
  await image.click()
  await expect(empty).toBeVisible()
  await expect(page.locator('pre')).toHaveCount(0)
})

test('OMP clears selections across projects and ignores late discovery even with identical model IDs', async ({
  page,
}) => {
  await setup(page, [key('First'), key('Slow'), key('Last', { project_id: 'limited' })])
  const pending = Promise.withResolvers<void>()
  const slow = Promise.withResolvers<void>()
  await page.route('**/api/v1/connect-clients/omp-options', async (route) => {
    const { apiKey } = route.request().postDataJSON()
    if (apiKey === 'sk-isolated-Slow') {
      slow.resolve()
      await pending.promise
    }
    const webSearch = apiKey === 'sk-isolated-Slow' ? 'disabled' : 'available'
    await route.fulfill({
      json: { data: { models: ompModels, imageGeneration: 'available', imageModelCount: 1, webSearch } },
    })
  })
  await page.route('**/api/v1/connect-clients/preview', (route) => {
    const { apiKey, omp } = route.request().postDataJSON()
    return route.fulfill({ json: { data: { paths: [], preview: apiKey.slice(-4) + JSON.stringify(omp) } } })
  })
  await openOmp(page)
  async function choose(name: string) {
    await page.locator('#cli-key').click()
    await page.getByRole('option', { name: new RegExp(name) }).click()
  }
  await choose('First')
  const search = page.getByRole('switch', { name: 'Stravia web search' })
  const image = page.getByRole('switch', { name: 'Stravia image generation' })
  await search.click()
  await image.click()
  await page.locator('#omp-compaction').click()
  await page.getByRole('option', { name: /Twin.*Chat/ }).click()
  await expect(page.locator('pre')).toContainText('"compactionModel":"Chat"')
  const cancelled = page.waitForEvent('requestfailed', (request) =>
    request.url().endsWith('/connect-clients/omp-options'),
  )
  await choose('Slow')
  await slow.promise
  await expect(page.getByText('Loading chat models and tools…')).toBeVisible()
  await expect(page.locator('pre')).toHaveCount(0)
  await page.getByRole('button', { name: 'Switch project: Default' }).click()
  await page.getByRole('searchbox', { name: 'Search projects' }).fill('Inference only')
  await page.getByRole('link', { name: 'Inference only', exact: true }).click()
  await expect(page).toHaveURL('/projects/limited/connect')
  await expect(page.locator('#cli-key')).toContainText('Last')
  await selectOmp(page)
  await expect(page.locator('pre')).toHaveText('Last{"webSearch":false,"imageGeneration":false}')
  pending.resolve()
  expect((await cancelled).failure()?.errorText).toContain('ABORTED')
  await expect(page.locator('#omp-compaction')).toHaveValue('')
  await expect(image).not.toBeChecked()
  await expect(search).not.toBeChecked()
  await search.click()
  await expect(page.locator('pre')).toHaveText('Last{"webSearch":true,"imageGeneration":false}')
})

test('OMP distinguishes discovery failure, missing search binding and disabled tools in Chinese', async ({ page }) => {
  await setup(page, [key('Empty'), key('Chat')])
  await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  let failed = true
  await page.route('**/api/v1/connect-clients/omp-options', (route) => {
    if (failed) return route.fulfill({ status: 503, json: { message: 'offline' } })
    const empty = route.request().postDataJSON().apiKey === 'sk-isolated-Empty'
    const data = {
      models: empty ? [] : ompModels,
      imageGeneration: empty ? 'no_models' : 'disabled',
      imageModelCount: 0,
      webSearch: empty ? 'unbound' : 'disabled',
    }
    return route.fulfill({ json: { data } })
  })
  await openOmp(page)
  await page.locator('#cli-key').click()
  await page.getByRole('option', { name: /Empty/ }).click()
  await expect(page.getByText('无法加载此密钥的模型和工具')).toBeVisible()
  await expect(page.locator('pre')).toHaveCount(0)
  failed = false
  await page.getByRole('button', { name: '重试' }).click()
  await expect(page.getByText('没有可用的对话模型或工具')).toBeVisible()
  await expect(page.getByText('项目未绑定搜索服务')).toBeVisible()
  await expect(page.getByText('此 API 密钥无可用生图模型')).toBeVisible()
  const search = page.getByRole('switch', { name: 'Stravia 联网搜索' })
  const image = page.getByRole('switch', { name: 'Stravia 生图' })
  await expect(search).toBeDisabled()
  await expect(image).toBeDisabled()
  await expect(page.locator('pre')).toHaveCount(0)
  await page.locator('#cli-key').click()
  await page.getByRole('option', { name: /Chat/ }).click()
  await expect(page.getByText('项目未启用联网搜索')).toBeVisible()
  await expect(page.getByText('项目未启用图片生成')).toBeVisible()
  await expect(search).toBeDisabled()
  await expect(image).toBeDisabled()
  await page.getByLabel('首选压缩模型', { exact: true }).click()
  await page.getByRole('option', { name: /Twin.*Chat/ }).click()
  await expect(page.getByText(/远程压缩.*其他候选模型/)).toBeVisible()
  for (const [href, path] of [
    ['/projects/default/features/web-search', 'features/web-search'],
    ['/projects/default/features/media-generation', 'features/media-generation'],
  ]) {
    await page.locator(`a[href="${href}"]`).click()
    await expect(page).toHaveURL(`/projects/default/${path}`)
    await page.getByRole('link', { name: '继续接入', exact: true }).click()
    await expect(page.locator('#cli-tool')).toContainText('OMP')
    await expect(page.locator('#cli-key')).toContainText('Chat')
    await expect(page.getByText(/远程压缩.*其他候选模型/)).toBeVisible()
  }
})

test('OMP can update only the installed extension after reopening without chat models or tools', async ({ page }) => {
  await setup(page, [key('Existing', { project_id: 'search' })])
  await page.route('**/api/v1/auth/state', (route) =>
    route.fulfill({ json: { mode: 'desktop', authenticated: true, setup_authorized: false, username: null } }),
  )
  await page.route('**/api/v1/connect-clients/omp-options', (route) =>
    route.fulfill({
      json: { data: { models: [], imageGeneration: 'disabled', imageModelCount: 0, webSearch: 'disabled' } },
    }),
  )
  const writes: unknown[] = []
  await page.exposeFunction('__connectClient', (command: string, input: { omp?: unknown }) => {
    if (command === 'apply_connect_client') writes.push(input)
    const paths = ['/home/reader/.omp/agent/extensions/stravia.js']
    if ('omp' in input) paths.push('/home/reader/.omp/agent/stravia.json')
    return { paths, preview: paths.join('\n') }
  })
  await installDesktop(page, {
    state: { status: 'ready', stage: 'desktop', progress: null, error: null, warnings: [], previousFailure: false },
  })
  await openOmp(page, 'search')
  await expect(page.getByText('No chat models or tools available')).toBeVisible()
  const upgrade = page.getByRole('switch', { name: 'Update extension only' })
  await upgrade.click()
  await expect(page.locator('#omp-compaction, #omp-image, #omp-search')).toHaveCount(0)
  await expect(page.locator('pre')).toHaveText('/home/reader/.omp/agent/extensions/stravia.js')
  await expect(page.getByRole('button', { name: 'Copy Agent prompt' })).toHaveCount(0)
  await page.getByRole('button', { name: 'Update extension only' }).click()
  const dialog = page.getByRole('alertdialog')
  await expect(dialog).toContainText('stravia.json will not change')
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  await expect(dialog).not.toBeVisible()
  expect(writes).toEqual([])
  await page.getByRole('button', { name: 'Update extension only' }).click()
  await dialog.getByRole('button', { name: 'Update extension only' }).click()
  await expect(page.getByText('Extension updated. Restart omp.')).toBeVisible()
  expect(writes).toEqual([{ tool: 'omp', host: new URL(page.url()).origin, apiKeyId: 'Existing', projectId: 'search' }])
  await upgrade.click()
  await expect(page.getByText('No chat models or tools available')).toBeVisible()
  await expect(page.getByRole('button', { name: 'Update extension only' })).toHaveCount(0)
})

test('OMP explains how to recover when no project has an active Key', async ({ page }) => {
  await setup(page, [key('Disabled', { is_enabled: false }), key('NoProject', { project_id: 'missing' })])
  await openOmp(page)
  await expect(page.locator('#cli-key')).toBeDisabled()
  await expect(page.getByText(/Enable or renew an API key and its project/)).toBeVisible()
  await expect(page.getByRole('button', { name: 'Manage API keys', exact: true })).toBeEnabled()
})

test('project access copies only the current project key and models for the selected protocol', async ({
  page,
  context,
}) => {
  await setup(page, [key('Personal'), key('Team', { project_id: 'limited' })])
  await context.grantPermissions(['clipboard-read', 'clipboard-write'])
  await page.route('**/api/v1/projects/limited/models', (route) =>
    route.fulfill({
      json: { data: [model, { ...model, id: 'other', model_id: 'other-route', display_name: 'Other model' }] },
    }),
  )
  await page.goto('/projects/default/connect')
  await expect(page.locator('#cli-key')).toContainText('Personal')
  await page.goto('/projects/limited/connect?tab=code')
  await page.locator('#code-model').click()
  await expect(page.getByRole('option', { name: /Other model/ })).toHaveCount(0)
  await page.getByRole('option', { name: /My model/ }).click()
  await expect(page.locator('#code-key')).toContainText('Team')
  await page.getByRole('tab', { name: 'cURL', exact: true }).click()
  await page.getByRole('button', { name: 'Copy', exact: true }).click()
  const copied = await page.evaluate(() => navigator.clipboard.readText())
  expect(copied).toContain('sk-isolated-Team')
  expect(copied).toContain('upstream-exact')
  expect(copied).not.toContain('sk-isolated-Personal')
})

test('Connect keeps an explicit key and client selection after managing credentials', async ({ page }) => {
  await setup(page, [key('Personal'), key('Separate')])
  await page.goto('/projects/default/connect')
  await expect(page.getByRole('button', { name: 'Copy configuration', exact: true })).toBeDisabled()
  await expect(page.getByRole('button', { name: 'Copy Agent prompt' })).toBeDisabled()
  await page.locator('#cli-key').click()
  await page.getByRole('option', { name: /Separate/ }).click()
  await page.locator('#cli-tool').click()
  await page.getByRole('option', { name: 'OpenCode', exact: true }).click()
  await page.getByRole('button', { name: 'Manage API keys', exact: true }).click()
  await expect(page).toHaveURL(/\/api-keys$/)
  await page.getByRole('link', { name: 'Continue setup', exact: true }).click()
  await expect(page.locator('#cli-tool')).toContainText('OpenCode')
  await expect(page.locator('#cli-key')).toContainText('Separate')
  await page
    .getByRole('navigation', { name: 'Primary navigation' })
    .getByRole('link', { name: 'API keys', exact: true })
    .click()
  await expect(page.getByRole('link', { name: 'Continue setup', exact: true })).toHaveCount(0)
})

test('Connect drops a moved key before resuming the original client', async ({ page }) => {
  const keys = [key('Moved'), key('Local')]
  await setup(page, keys)
  await page.goto('/projects/default/connect')
  await page.locator('#cli-key').click()
  await page.getByRole('option', { name: /Moved/ }).click()
  await page.getByRole('button', { name: 'Manage API keys', exact: true }).click()
  await expect(page).toHaveURL(/\/projects\/default\/api-keys$/)
  keys[0].project_id = 'limited'
  await page.getByRole('link', { name: 'Continue setup', exact: true }).click()
  await expect(page.locator('#cli-key')).toContainText('Local')
  await page.locator('#cli-key').click()
  await expect(page.getByRole('option', { name: /Local/ })).toBeVisible()
  await expect(page.getByRole('option', { name: /Moved/ })).toHaveCount(0)
})

test('Connect exposes recovery without eligible keys and retains code choices on return', async ({ page }) => {
  const keys = [key('Disabled', { is_enabled: false })]
  await setup(page, keys)
  await page.goto('/projects/default/connect')
  await expect(page.locator('#cli-key')).toBeDisabled()
  await expect(page.getByText('No eligible API key')).toBeVisible()
  await page.getByRole('tab', { name: 'Code', exact: true }).click()
  await page.locator('#code-protocol').click()
  await page.getByRole('option', { name: 'Open Responses', exact: true }).click()
  await page.locator('#code-model').click()
  await page.getByRole('option', { name: /My model/ }).click()
  await page.getByRole('tab', { name: 'cURL', exact: true }).click()
  await page.getByRole('button', { name: 'Manage API keys', exact: true }).click()
  keys.push(key('New key'))
  await page.getByRole('link', { name: 'Continue setup', exact: true }).click()
  await expect(page.getByRole('tab', { name: 'Code', exact: true })).toHaveAttribute('aria-selected', 'true')
  await expect(page.locator('#code-protocol')).toContainText('Open Responses')
  await expect(page.locator('#code-model')).toHaveValue('My model')
  await expect(page.locator('#code-key')).toContainText('New key')
  await expect(page.getByRole('tab', { name: 'cURL', exact: true })).toHaveAttribute('aria-selected', 'true')
  await expect(page.getByRole('button', { name: 'Copy', exact: true })).toBeEnabled()
})

async function confirmAgentPrompt(page: Page): Promise<void> {
  await page.getByRole('button', { name: 'Copy Agent prompt' }).click()
  const dialog = page.getByRole('alertdialog')
  await dialog.getByRole('button', { name: 'Copy Agent prompt' }).click()
  await expect(dialog).not.toBeVisible()
}

// Exercise the browser's deferred ClipboardItem without sharing the OS clipboard with parallel tests.
async function captureAgentPrompt(page: Page): Promise<void> {
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'clipboard', {
      value: {
        writeText(text: string) {
          Object.assign(window, { copiedText: text })
          return Promise.resolve()
        },
        async write([item]: ClipboardItem[]) {
          try {
            const data = await item.getType('text/plain')
            const text = await data.text()
            Object.assign(window, { copiedPrompt: text, copiedText: text })
          } catch (error) {
            Object.assign(window, { copiedPrompt: null })
            throw error
          }
        },
      },
    })
  })
}

function copiedPrompt(page: Page) {
  return page.evaluate(() => (window as Window & { copiedPrompt?: string | null }).copiedPrompt)
}

test('Agent prompt only issues on confirmation and copies a link, never the selected key', async ({ page }) => {
  await captureAgentPrompt(page)
  const selected = key('Selected', { project_id: 'limited' })
  await setup(page, [key('Other'), selected])
  const requests: unknown[] = []
  await page.route('**/api/v1/connect-clients/prompts', (route) => {
    requests.push(route.request().postDataJSON())
    return route.fulfill({ json: { data: { url: new URL('/setup/once', page.url()).href } } })
  })
  await page.goto('/projects/limited/connect')
  await page.getByRole('button', { name: 'Copy Agent prompt' }).click()
  const dialog = page.getByRole('alertdialog')
  await expect(dialog).toContainText('Anyone with the link')
  await expect(dialog).toContainText('15 minutes')
  await expect(dialog).toContainText('30 minutes after its first successful use')
  await expect(dialog).toContainText('45 minutes after copying')
  await expect(dialog).toContainText('reusable until')
  await expect(dialog).toContainText('whichever comes first')
  await expect(dialog).toContainText('Link expiry does not revoke the API key.')
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  await expect(dialog).not.toBeVisible()
  expect(requests).toEqual([])
  await confirmAgentPrompt(page)
  await expect.poll(() => copiedPrompt(page)).toContain('/setup/once')
  await expect(page.getByText(/Prompt copied\. Paste it into a trusted AI assistant/)).toBeVisible()
  expect(requests).toMatchObject([{ projectId: 'limited', keyId: selected.id, input: { tool: 'codex-cli' } }])
  const copied = await copiedPrompt(page)
  expect(copied).toContain(new URL('/setup/once', page.url()).href)
  expect(copied).toContain('Codex CLI')
  expect(copied).not.toContain(selected.key)
  await expect(page.locator('body')).not.toContainText('/setup/once')
})

async function captureLegacyCopy(page: Page): Promise<void> {
  await page.evaluate(() => {
    Object.defineProperty(navigator, 'clipboard', { value: undefined })
    Object.defineProperty(navigator, 'userActivation', { value: { isActive: false } })
    // 在浏览器的原生复制事件中读取选区，不覆盖并行测试的系统剪贴板。
    document.addEventListener('copy', (event) => {
      event.preventDefault()
      Object.assign(window, { copiedPrompt: window.getSelection()?.toString() })
    })
  })
}

test('OMP copies without a second click even when user activation reports inactive', async ({ page }) => {
  const selected = key('Personal')
  await setup(page, [selected])
  await openOmp(page)
  const url = new URL('/setup/fallback', page.url()).href
  await page.route('**/api/v1/connect-clients/prompts', (route) => route.fulfill({ json: { data: { url } } }))
  await captureLegacyCopy(page)
  await confirmAgentPrompt(page)
  await expect(page.getByText(/Prompt copied\./)).toBeVisible()
  const copied = await copiedPrompt(page)
  expect(copied).toContain(url)
  expect(copied).toContain('OMP')
  expect(copied).not.toContain(selected.key)
  const values = await page.evaluate(() => Array.from(document.querySelectorAll('textarea'), (field) => field.value))
  expect(values).not.toContain(copied)
})

test('Agent prompt reuses the link on a fresh click but not after cancel or expiry', async ({ page }) => {
  await page.clock.install()
  await setup(page, [key('Personal')])
  await openOmp(page)
  await captureLegacyCopy(page)
  let issued = 0
  await page.route('**/api/v1/connect-clients/prompts', (route) => {
    const url = new URL(`/setup/issued-${++issued}`, page.url()).href
    return route.fulfill({ json: { data: { url } } })
  })
  const dialog = page.getByRole('alertdialog')
  const copy = dialog.getByRole('button', { name: 'Copy Agent prompt' })
  for (const action of ['cancel', 'expire', 'copy']) {
    await page.getByRole('button', { name: 'Copy Agent prompt' }).click()
    await expect(dialog).toContainText('Share access')
    // 仅拒绝签发后的首次复制，再次点击时执行浏览器原生复制。
    await page.evaluate(() => {
      document.execCommand = () => {
        Reflect.deleteProperty(document, 'execCommand')
        return false
      }
    })
    await copy.click()
    await expect(dialog).toContainText('Prompt ready')
    await expect(dialog).not.toContainText('/setup/')
    expect(await copiedPrompt(page)).toBeUndefined()
    if (action === 'cancel') await dialog.getByRole('button', { name: 'Cancel' }).click()
    else if (action === 'expire') await page.clock.fastForward(60_001)
    else await copy.click()
    await expect(dialog).not.toBeVisible()
  }
  await expect(page.getByText(/Prompt copied\./)).toBeVisible()
  expect(await copiedPrompt(page)).toContain('/setup/issued-3')
  expect(issued).toBe(3)
})

test('Extension prompt rejects a foreign link and reports clipboard denial without exposing the link', async ({
  page,
}) => {
  await setup(page, [key('Personal')])
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'clipboard', {
      value: { writeText: (text: string) => Promise.reject(new Error(text)) },
    })
  })
  let url = 'https://example.invalid/setup/foreign'
  await page.route('**/api/v1/connect-clients/prompts', (route) => route.fulfill({ json: { data: { url } } }))
  await openOmp(page)
  await confirmAgentPrompt(page)
  await expect(page.getByText(/Could not create the Agent prompt/)).toBeVisible()
  url = new URL('/setup/denied', page.url()).href
  await confirmAgentPrompt(page)
  await expect(page.getByText(/Could not copy the Agent prompt/)).toBeVisible()
  await expect(page.locator('body')).not.toContainText('/setup/')
  await expect(page.getByText(/Prompt copied\./)).toHaveCount(0)
})

async function startPendingPrompt(page: Page) {
  await setup(page, [key('Personal')])
  await captureAgentPrompt(page)
  const started = Promise.withResolvers<void>()
  const release = Promise.withResolvers<void>()
  await page.route('**/api/v1/connect-clients/prompts', async (route) => {
    started.resolve()
    await release.promise
    await route.fulfill({ json: { data: { url: new URL('/setup/stale', page.url()).href } } })
  })
  await page.goto('/projects/default/connect')
  await confirmAgentPrompt(page)
  await started.promise
  return release
}

test('Changing clients cancels an outstanding prompt instead of copying a stale link', async ({ page }) => {
  const release = await startPendingPrompt(page)
  await selectOmp(page)
  release.resolve()
  await expect.poll(() => copiedPrompt(page)).toBeNull()
  await expect(page.getByRole('button', { name: 'Copy Agent prompt' })).toBeEnabled()
  await expect(page.getByText(/Prompt copied\./)).toHaveCount(0)
})

test('Manual copy supersedes a pending Agent prompt', async ({ page }) => {
  const release = await startPendingPrompt(page)
  await page.getByRole('button', { name: 'Copy configuration', exact: true }).click()
  release.resolve()
  await expect.poll(() => copiedPrompt(page)).toBeNull()
  expect(await page.evaluate(() => (window as Window & { copiedText?: string }).copiedText)).toBe(
    await page.locator('pre.route-code-plane').textContent(),
  )
})

test('Copy failure never reports success and leaves the configuration available', async ({ page }) => {
  await setup(page, [key('Personal')])
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'clipboard', { value: { writeText: () => Promise.reject(new Error('denied')) } })
  })
  await page.goto('/projects/default/connect')
  await page.getByRole('button', { name: 'Copy configuration', exact: true }).click()
  await expect(page.getByText('Could not copy to clipboard')).toBeVisible()
  await expect(page.getByText('Copied to clipboard.', { exact: true })).toHaveCount(0)
  await expect(page.locator('pre')).toBeVisible()
})

test('Connect config preview fills the available page height', async ({ page }) => {
  await page.setViewportSize({ width: 1568, height: 853 })
  await setup(page, [key('Personal')])
  await page.goto('/projects/default/connect')
  const cliPreview = page.getByRole('tabpanel').locator('pre.route-code-plane')
  await expect(cliPreview).toBeVisible()
  // 高窗口必须越过旧的 32rem 上限，短配置也应填满剩余空间。
  for (const height of [853, 1384]) {
    await page.setViewportSize({ width: 1568, height })
    await expect
      .poll(async () => {
        const mainBox = (await page.getByRole('main').boundingBox())!
        const previewBox = (await cliPreview.boundingBox())!
        return mainBox.y + mainBox.height - previewBox.y - previewBox.height
      })
      .toBeLessThanOrEqual(24)
  }

  await page.getByRole('tab', { name: 'Code', exact: true }).click()
  await page.locator('#code-model').click()
  await page.getByRole('option', { name: /My model/ }).click()
  const codePreview = page.getByRole('tabpanel').locator('pre.route-code-plane')
  await expect(codePreview).toBeVisible()
  const codeBox = await codePreview.boundingBox()
  expect(codeBox!.y + codeBox!.height).toBeGreaterThan(1384 - 80)

  await page.setViewportSize({ width: 800, height: 900 })
  await expect.poll(async () => (await codePreview.boundingBox())!.height).toBeGreaterThanOrEqual(384)
  await page.getByRole('tab', { name: 'Clients', exact: true }).click()
  await expect.poll(async () => (await cliPreview.boundingBox())!.height).toBeGreaterThanOrEqual(384)
  await cliPreview.scrollIntoViewIfNeeded()
  await expect(cliPreview).toBeInViewport()
})

test('Connect shrinks the config preview on short windows instead of scrolling the page', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 640 })
  await setup(page, [key('Personal')])
  await page.route('**/api/v1/connect-clients/preview', (route) =>
    route.fulfill({
      json: {
        data: { paths: [], preview: Array.from({ length: 120 }, (_, index) => `line_${index} = "value"`).join('\n') },
      },
    }),
  )
  await page.goto('/projects/default/connect')
  const preview = page.locator('pre.route-code-plane')
  await expect(preview).toBeVisible()
  const main = page.getByRole('main')
  await expect.poll(async () => main.evaluate((el) => el.scrollHeight - el.clientHeight)).toBeLessThanOrEqual(1)
  const previewBox = await preview.evaluate((el) => ({ scroll: el.scrollHeight, client: el.clientHeight }))
  expect(previewBox.scroll).toBeGreaterThan(previewBox.client)
  expect(previewBox.client).toBeLessThan(512)
})

test('Claude requires all four mappings while other clients do not ask for a default model', async ({ page }) => {
  await setup(page, [key('Personal')])
  await page.goto('/projects/default/connect')
  await expect(page.locator('#cli-default-model')).toHaveCount(0)
  await page.locator('#cli-tool').click()
  await page.getByRole('option', { name: 'Claude Code', exact: true }).click()
  for (const id of ['cli-default-model', 'cli-haiku-model', 'cli-sonnet-model', 'cli-opus-model']) {
    await expect(page.getByRole('button', { name: 'Copy configuration', exact: true })).toBeDisabled()
    await page.locator(`#${id}`).click()
    await page.getByRole('option', { name: /My model/ }).click()
    await expect(page.getByRole('listbox')).toHaveCount(0)
  }
  await expect(page.getByRole('button', { name: 'Copy configuration', exact: true })).toBeEnabled()
})

test('Wide workspace stacks labels over bounded controls sharing one column, including Claude mappings', async ({
  page,
}) => {
  await page.setViewportSize({ width: 2560, height: 1440 })
  await setup(page, [key('Personal')])
  await page.goto('/projects/default/connect')
  await page.locator('#cli-tool').click()
  await page.getByRole('option', { name: 'Claude Code', exact: true }).click()
  const ids = ['cli-tool', 'cli-key', 'cli-default-model', 'cli-haiku-model', 'cli-sonnet-model', 'cli-opus-model']
  await expect(page.locator('#cli-opus-model')).toBeVisible()
  const workspace = (await page.locator('.route-page').boundingBox())!
  expect(Math.abs(workspace.width - 1920)).toBeLessThanOrEqual(1)
  const boxes = []
  // 模型搜索框的可见边框在外层容器上，统一量控件列里的直接子元素。
  for (const id of ids) boxes.push((await page.locator(`[data-slot="connect-control"]:has(#${id}) > *`).boundingBox())!)
  const right = boxes[0].x + boxes[0].width
  for (const box of boxes) {
    expect(box.width).toBeGreaterThanOrEqual(18 * 16 - 0.5)
    expect(box.width).toBeLessThanOrEqual(24 * 16 + 0.5)
    expect(Math.abs(box.x - boxes[0].x)).toBeLessThanOrEqual(0.5)
    expect(Math.abs(box.x + box.width - right)).toBeLessThanOrEqual(0.5)
  }
  // 标签在控件上方。
  const label = (await page.locator('label[for="cli-key"]').boundingBox())!
  expect(label.y + label.height).toBeLessThanOrEqual(boxes[1].y)
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true)
})

test('Long selected values truncate inside the bounded select and keep the chevron visible', async ({ page }) => {
  const longName = 'Production-automation-credential-for-the-nightly-release-and-rollback-pipeline'
  await setup(page, [key(longName)])
  await page.setViewportSize({ width: 2560, height: 1440 })
  await page.goto('/projects/default/connect')
  await page.getByRole('tab', { name: 'Code', exact: true }).click()
  await page.locator('#code-model').click()
  await page.getByRole('option', { name: /My model/ }).click()
  await expect(page.locator('#code-key')).toContainText(longName)
  for (const id of ['code-protocol', 'code-model', 'code-key']) {
    const trigger = page.locator(`#${id}`)
    await expect(trigger).toBeVisible()
    const overflow = await trigger.evaluate((el) => el.scrollWidth - el.clientWidth)
    expect(overflow, `${id} content must not overflow its trigger`).toBeLessThanOrEqual(0)
  }
  const truncated = await page.locator('#code-key > span').evaluate((el) => el.scrollWidth > el.clientWidth)
  expect(truncated).toBe(true)
})

test('Narrow control column stacks label above a bounded select and splits only at workspace width', async ({
  page,
}) => {
  await setup(page, [key('Personal')])
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/projects/default/connect')
  const select = page.locator('#cli-key')
  await expect(select).toBeVisible()
  const label = (await page.locator('label[for="cli-key"]').boundingBox())!
  const stacked = (await select.boundingBox())!
  expect(label.y + label.height).toBeLessThanOrEqual(stacked.y)
  expect(stacked.width).toBeGreaterThan(256)
  expect(stacked.width).toBeLessThanOrEqual(448 + 0.5)
  // 两栏：控制列在左、预览在右。
  const preview = (await page.locator('pre.route-code-plane').boundingBox())!
  expect(preview.x).toBeGreaterThan(stacked.x + stacked.width)
  // 工作区不足 68rem：单栏，预览在控件之下，页面不横向溢出。
  await page.setViewportSize({ width: 1100, height: 900 })
  await expect
    .poll(async () => (await page.locator('pre.route-code-plane').boundingBox())!.x)
    .toBeLessThan((await select.boundingBox())!.x + 1)
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true)
})

test('Optional explanations live in help tooltips and no descriptive copy repeats the header or client', async ({
  page,
}) => {
  await setup(page, [key('Personal')])
  await page.goto('/projects/default/connect')
  await expect(page.locator('pre.route-code-plane')).toBeVisible()
  await page.getByRole('button', { name: 'More about this field' }).first().focus()
  await expect(page.locator('[data-slot="tooltip-content"]')).toBeVisible()
  // 已选可用密钥：不出现阻碍原因，创建仍是可达的次要入口。
  await expect(page.getByText('No eligible API key')).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Create an API key', exact: true })).toBeVisible()
})

test('Choosing client and key is local view state and never sends a save request', async ({ page }) => {
  const writes: string[] = []
  page.on('request', (request) => {
    const url = new URL(request.url())
    if (
      request.method() !== 'GET' &&
      url.pathname.startsWith('/api/') &&
      !url.pathname.endsWith('/connect-clients/preview') &&
      !url.pathname.endsWith('/connect-clients/omp-options') &&
      !url.pathname.endsWith('/updates/check')
    )
      writes.push(`${request.method()} ${url.pathname}`)
  })
  await setup(page, [key('Personal'), key('Separate')])
  await page.goto('/projects/default/connect')
  await page.locator('#cli-key').click()
  await page.getByRole('option', { name: /Separate/ }).click()
  await page.locator('#cli-tool').click()
  await page.getByRole('option', { name: 'OpenCode', exact: true }).click()
  await expect(page.getByRole('button', { name: 'Copy', exact: true })).toBeEnabled()
  await expect(page.getByRole('button', { name: /^(Save|Cancel)/ })).toHaveCount(0)
  expect(writes).toEqual(['POST /api/v1/api-keys/Separate/reveal'])
})

test('On a phone the preview starts earlier than the old layout and keeps its minimum height', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 })
  await setup(page, [key('Personal')])
  await page.goto('/projects/default/connect')
  const preview = page.locator('pre.route-code-plane')
  await expect(preview).toBeVisible()
  const box = await preview.evaluate((el) => {
    const rect = el.getBoundingClientRect()
    return { top: rect.top + window.scrollY, height: rect.height }
  })
  // 旧布局预览起于 y≈705（含眉题、描述与工具说明）。
  expect(box.top).toBeLessThan(705)
  expect(box.height).toBeGreaterThanOrEqual(384)
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true)
})

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`Stravia CLI follows the experimental switch in an open bookmark (${locale})`, async ({ page, context }) => {
    await setup(page, [key('Private')])
    await page.addInitScript((language) => localStorage.setItem('stravia-locale', language), locale)
    await page.goto('/projects/default/connect?tab=stravia-cli')
    const tab = page.getByRole('tab', { name: 'Stravia CLI' })
    const guide = page.getByRole('tabpanel', { name: 'Stravia CLI' })
    await expect(page.locator('#cli-key')).toBeVisible()
    await expect(tab).toHaveCount(0)
    await expect(guide).toHaveCount(0)

    const settings = await context.newPage()
    await prepareApp(settings)
    await settings.goto('/account#experimental-features')
    await expect(settings.locator('#experimental-features')).toContainText('Stravia CLI')
    await expect(settings.locator('#cli-devices')).toHaveCount(0)
    const toggle = settings.locator('#experimental-features-enabled')
    await toggle.click()
    await expect(settings.locator('#cli-devices')).toBeVisible()
    await expect(tab).toHaveAttribute('aria-selected', 'true')
    await expect(guide).toContainText(locale === 'zh-CN' ? '实验性功能' : 'experimental')
    await toggle.click()
    await expect(tab).toHaveCount(0)
    await expect(guide).toHaveCount(0)
    await expect(page.locator('#cli-key')).toBeVisible()
  })

  test(`Desktop CLI uses the app address without applying a client configuration (${locale})`, async ({ page }) => {
    await page.addInitScript(() => localStorage.setItem('stravia-experimental-features', 'true'))
    await setup(page, [key('Private')])
    await page.route('**/api/v1/auth/state', (route) =>
      route.fulfill({ json: { mode: 'desktop', authenticated: true, setup_authorized: false, username: null } }),
    )
    await installDesktop(page, {
      state: { status: 'ready', stage: 'desktop', progress: null, error: null, warnings: [], previousFailure: false },
      locale,
    })
    await page.goto('/projects/default/connect?tab=stravia-cli')
    const guide = page.getByRole('tabpanel', { name: 'Stravia CLI' })
    await expect(guide).toContainText('stravia login --instance ' + new URL(page.url()).origin)
    await expect(guide).toContainText(locale === 'zh-CN' ? '在应用内批准' : 'approve in the app')
    await expect(guide).not.toContainText('--device')
    await expect(guide).not.toContainText('sk-isolated-Private')
    const calls = await page.evaluate(() => Reflect.get(window, '__desktopCalls') as string[])
    expect(calls).not.toContain('apply_connect_client')
    expect(calls).not.toContain('plan_connect_client')
  })

  test(`Stravia CLI offers standalone packages and safe Agent instructions (${locale})`, async ({ page, context }) => {
    await page.addInitScript(() => localStorage.setItem('stravia-experimental-features', 'true'))
    await setup(page, [key('Private')])
    await context.grantPermissions(['clipboard-read', 'clipboard-write'])
    await page.addInitScript((language) => localStorage.setItem('stravia-locale', language), locale)
    await page.setViewportSize({ width: 320, height: 640 })
    await page.goto('/projects/default/connect')
    await page.getByRole('tab', { name: 'Stravia CLI' }).click()
    const guide = page.getByRole('tabpanel', { name: 'Stravia CLI' })
    const english = locale === 'en-US'
    const platform = guide.getByRole('combobox', { name: english ? 'Platform' : '平台' })
    for (const [label, suffix, checksum] of [
      ['Linux GNU · x64', 'linux-x86_64-gnu.tar.gz', 'sha256sum'],
      ['Linux GNU · ARM64', 'linux-aarch64-gnu.tar.gz', 'sha256sum'],
      ['macOS · x64', 'darwin-x86_64.tar.gz', 'shasum -a 256'],
      ['macOS · ARM64', 'darwin-aarch64.tar.gz', 'shasum -a 256'],
      ['Windows · x64', 'windows-x86_64.zip', 'Get-FileHash'],
      ['Windows · ARM64', 'windows-aarch64.zip', 'Get-FileHash'],
    ]) {
      await platform.click()
      await page.getByRole('option', { name: label, exact: true }).click()
      await expect(guide).toContainText(`stravia-cli-v<VERSION>-${suffix}`)
      await expect(guide).toContainText(checksum)
      await expect(guide).toContainText(label.startsWith('Windows') ? 'stravia.exe' : 'install -m 755 stravia')
    }
    await expect(guide).toContainText('SHA256SUMS')
    await expect(guide).toContainText('stravia --version')
    await expect(guide).toContainText('stravia --help')
    await expect(guide).toContainText(english ? 'browser' : '浏览器')
    await expect(guide).toContainText('stravia login --device --instance ' + new URL(page.url()).origin)
    await expect(guide).toContainText('Desktop')
    await expect(guide).toContainText(english ? 'eight-character' : '八位')
    await expect(guide).not.toContainText('sk-isolated-Private')
    await expect(guide).not.toContainText('mcpServers')
    await expect(guide.getByRole('button', { name: english ? 'Write configuration' : '写入配置' })).toHaveCount(0)
    await guide.getByRole('button', { name: english ? 'Copy Agent instructions' : '复制 Agent 指引' }).click()
    const instructions = await page.evaluate(() => navigator.clipboard.readText())
    expect(instructions).toContain('stravia status')
    expect(instructions).toContain('stravia commands')
    expect(instructions).toContain('--help')
    expect(instructions).toContain('stravia tools list --json')
    expect(instructions).toContain('stravia tools describe')
    expect(instructions).toContain('stravia tools call')
    expect(instructions).not.toMatch(/sk-isolated|Bearer|mcpServers|--yes/)
    expect(await guide.evaluate((el) => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(1)
  })

  test(`Retired MCP bookmarks cannot generate snippets; CLI explains result ownership (${locale})`, async ({
    page,
  }) => {
    const english = locale === 'en-US'
    await setup(page, [key('Private')])
    await page.addInitScript((language) => localStorage.setItem('stravia-locale', language), locale)
    await page.setViewportSize({ width: 320, height: 640 })
    await page.addInitScript(() => localStorage.setItem('stravia-experimental-features', 'true'))
    await page.goto('/projects/search/connect?tab=mcp')
    const cli = page.getByRole('tab', { name: 'Stravia CLI' })
    await expect(cli).toBeVisible()
    await expect(page.getByRole('tab', { name: 'MCP', exact: true })).toHaveCount(0)
    await expect(page.getByRole('main')).not.toContainText('mcpServers')
    await cli.click()
    await expect(page).toHaveURL(/\/projects\/search\/connect\?tab=stravia-cli$/)
    await page.reload()
    const guide = page.getByRole('tabpanel', { name: 'Stravia CLI' })
    await expect(guide).toContainText(english ? 'administrator permissions' : '管理员权限')
    await expect(guide).toContainText(english ? 'paid project' : '付费项目')
    await expect(guide).toContainText('stravia init')
    await expect(guide).toContainText(english ? 'this page: search' : '本页为 search')
    await expect(guide).toContainText(english ? 'read or alter' : '读取或篡改')
    const migration = guide.getByText(
      english
        ? 'Migrating from inbound MCP: retrieve private results and review uploads before upgrading'
        : '从入站 MCP 迁移：升级前取回私有结果并检查上传设置',
      { exact: true },
    )
    await expect(migration).toBeVisible()
    const instructions = guide.getByText(english ? /Update clients manually/ : /请手动更新客户端/)
    await expect(instructions).toBeHidden()
    await migration.click()
    await expect(instructions).toBeVisible()
    await expect(guide).toContainText(english ? 'Inbound MCP is no longer available' : '入站 MCP 已停用')
    await expect(guide).toContainText(english ? 'original API key' : '原 API 密钥')
    await expect(guide).toContainText(english ? 'won’t rewrite' : '不会自动改写')
    await expect(guide).toContainText(english ? 'private results' : '私有结果')
    await expect(guide).toContainText(english ? 'upload instructions' : '上传指引')
    await expect(guide).toContainText(english ? 'temporary upload grants' : '临时上传授权')
    await expect(guide).not.toContainText('sk-isolated-Private')
    expect(await guide.evaluate((el) => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(1)
  })
}

test('Codex surfaces web search requirements inline with status-aware actions and preserves setup across web search', async ({
  page,
}) => {
  let webSearchEnabled = false
  await setup(page, [key('InjectionOff'), key('InjectionOn', { transparent_injection_enabled: true })])
  await page.route('**/api/v1/projects/default/capabilities', (route) =>
    route.fulfill({ json: { data: projectCapabilitiesFixture('default', webSearchEnabled) } }),
  )
  await page.goto('/projects/default/connect')

  const notices = page.locator('[data-slot="connect-client-notices"]')
  // Native search depends on the project, not the Key’s automatic injection switch.
  await page.locator('#cli-key').click()
  await page.getByRole('option', { name: /InjectionOff/ }).click()
  await expect(notices.getByRole('link', { name: 'Edit key permissions', exact: true })).toHaveCount(0)
  await expect(notices.getByText('Web search not ready — chats may return 403')).toBeVisible()
  await expect(notices.getByRole('link', { name: 'Open web search', exact: true })).toHaveAttribute(
    'href',
    '/projects/default/features/web-search',
  )
  await expect(notices.getByText('web_search = "disabled"')).toBeVisible()

  await page.locator('#cli-key').click()
  await page.getByRole('option', { name: /InjectionOn/ }).click()
  await expect(notices.getByRole('link', { name: 'Open web search', exact: true })).toBeVisible()
  await expect(notices.getByRole('link', { name: 'Edit key permissions', exact: true })).toHaveCount(0)

  // 从「前往联网搜索」跳转并返回「继续接入」，状态刷新为已就绪，并保留选择。
  await notices.getByRole('link', { name: 'Open web search', exact: true }).click()
  await expect(page).toHaveURL(/\/projects\/default\/features\/web-search$/)
  webSearchEnabled = true
  await page.getByRole('link', { name: 'Continue setup', exact: true }).click()
  await expect(page).toHaveURL(/\/connect/)
  await expect(page.locator('#cli-key')).toContainText('InjectionOn')
  await expect(notices.getByText('Web search is enabled for this project.')).toBeVisible()
  await expect(notices.getByText('Web search not ready — chats may return 403')).toHaveCount(0)
  await expect(notices.getByText('web_search = "disabled"')).toBeVisible()
})

test('Antigravity surfaces non-loopback HTTP warning and web search notice in the same control-column slot', async ({
  page,
  baseURL,
}) => {
  const nonLoopbackOrigin = 'http://gateway.example.test'
  await page.route(`${nonLoopbackOrigin}/**`, async (route) => {
    const response = await route.fetch({ url: route.request().url().replace(nonLoopbackOrigin, baseURL!) })
    await route.fulfill({ response })
  })
  await setup(page, [key('InjectionOff'), key('InjectionOn', { transparent_injection_enabled: true })])
  await page.route('**/api/v1/projects/default/capabilities', (route) =>
    route.fulfill({ json: { data: projectCapabilitiesFixture('default', true) } }),
  )

  // 回环地址（127.0.0.1）：不应出现非本机 HTTPS 告警，只呈现联网搜索状态。
  await page.goto('/projects/default/connect')
  await page.locator('#cli-tool').click()
  await page.getByRole('option', { name: 'Antigravity / agy CLI', exact: true }).click()
  const notices = page.locator('[data-slot="connect-client-notices"]')
  await expect(notices.getByText('HTTPS required for non-local address')).toHaveCount(0)
  await expect(notices.getByText('web_search = "disabled"')).toHaveCount(0)

  // 非回环明文 HTTP：同一槽位同时呈现 HTTPS 告警与联网搜索权限状态。
  await page.goto(`${nonLoopbackOrigin}/projects/default/connect`)
  await page.locator('#cli-tool').click()
  await page.getByRole('option', { name: 'Antigravity / agy CLI', exact: true }).click()
  await expect(notices.getByText('HTTPS required for non-local address')).toBeVisible()
  await expect(notices.getByText(nonLoopbackOrigin)).toBeVisible()
  await expect(notices.getByText('web_search = "disabled"')).toHaveCount(0)

  // The project’s search status is independent of the selected Key.
  await page.locator('#cli-key').click()
  await page.getByRole('option', { name: /InjectionOff/ }).click()
  await expect(notices.getByRole('link', { name: 'Edit key permissions', exact: true })).toHaveCount(0)
  await expect(notices.getByText('Web search is enabled for this project.')).toBeVisible()

  await page.locator('#cli-key').click()
  await page.getByRole('option', { name: /InjectionOn/ }).click()
  await expect(notices.getByText('Web search is enabled for this project.')).toBeVisible()
  await expect(notices.getByText('Web search is not ready')).toHaveCount(0)

  // 切换到 Claude Code：同样展示联网搜索状态，但不出现非回环 HTTP 告警或 Codex 禁用项。
  await page.locator('#cli-tool').click()
  await page.getByRole('option', { name: 'Claude Code', exact: true }).click()
  await expect(notices.getByText('HTTPS required for non-local address')).toHaveCount(0)
  await expect(notices.getByText('web_search = "disabled"')).toHaveCount(0)
  await expect(notices.getByText('Web search is enabled for this project.')).toBeVisible()

  await page.locator('#cli-key').click()
  await page.getByRole('option', { name: /InjectionOff/ }).click()
  await expect(notices.getByRole('link', { name: 'Edit key permissions', exact: true })).toHaveCount(0)
  await expect(notices.getByText('Web search is enabled for this project.')).toBeVisible()

  // 切换到其他客户端（OpenCode）：该提示槽位完全隐藏。
  await page.locator('#cli-tool').click()
  await page.getByRole('option', { name: 'OpenCode', exact: true }).click()
  await expect(notices).toHaveCount(0)
})

test('Connect Code tab supports OpenAI and Gemini image generation protocols and parameters', async ({ page }) => {
  await setup(page, [key('ImgKey')])
  const imageRoute: Route = {
    ...model,
    id: 'img-route-one',
    model_id: 'nano-banana',
    display_name: 'Studio Image',
    purpose: 'image_generation',
  }
  await page.route('**/api/v1/projects/*/models', (route) => route.fulfill({ json: { data: [model, imageRoute] } }))

  await page.goto('/projects/default/connect?tab=code')
  await page.locator('#code-protocol').click()
  await page.getByRole('option', { name: 'OpenAI Images (Text-to-Image)', exact: true }).click()

  // Model selector filters to image_generation routes only.
  await page.locator('#code-model').click()
  await expect(page.getByRole('option', { name: /Studio Image/ })).toBeVisible()
  await expect(page.getByRole('option', { name: /My model/ })).toHaveCount(0)
  await page.getByRole('option', { name: /Studio Image/ }).click()

  await page.locator('#code-image-size').click()
  await page.getByRole('option', { name: '1792x1024 (16:9 · 1K)', exact: true }).click()
  await page.locator('#code-image-format').click()
  await page.getByRole('option', { name: 'Signed download URL', exact: true }).click()
  await page.locator('#code-image-n').fill('2')

  await page.getByRole('tab', { name: 'cURL', exact: true }).click()
  const codeBlock = page.locator('[aria-labelledby="code-output-title"] pre.route-code-plane')
  await expect(codeBlock).toContainText('/v1/images/generations')
  await expect(codeBlock).toContainText('"model":"nano-banana"')
  await expect(codeBlock).toContainText('"size":"1792x1024"')
  await expect(codeBlock).toContainText('"response_format":"url"')
  await expect(codeBlock).toContainText('"n":2')

  // Switch to OpenAI Edits.
  await page.locator('#code-protocol').click()
  await page.getByRole('option', { name: 'OpenAI Images (Image-to-Image / Edit)', exact: true }).click()
  await expect(codeBlock).toContainText('/v1/images/edits')
  await expect(codeBlock).toContainText('-F "image[]=@./reference.png"')

  // Switch to Gemini Image with image-to-image + streamGenerateContent.
  await page.locator('#code-protocol').click()
  await page.getByRole('option', { name: 'Google Gemini Image', exact: true }).click()
  await page.locator('#code-gemini-mode').click()
  await page.getByRole('option', { name: 'Image-to-image and editing', exact: true }).click()
  await page.locator('#code-gemini-stream').click()
  await page.getByRole('option', { name: 'SSE stream', exact: true }).click()
  await expect(codeBlock).toContainText('/v1beta/models/nano-banana:streamGenerateContent?alt=sse')
  await expect(codeBlock).toContainText('"inlineData"')
})

test('OpenCode can enable and retire search and image tools independently in the installation preview', async ({
  page,
}) => {
  await setup(page, [key('Personal')])
  await page.route('**/api/v1/connect-clients/omp-options', (route) =>
    route.fulfill({
      json: { data: { models: ompModels, imageGeneration: 'available', imageModelCount: 1, webSearch: 'available' } },
    }),
  )
  const planned: unknown[] = []
  await page.route('**/api/v1/connect-clients/preview', (route) => {
    const { tool, omp } = route.request().postDataJSON()
    if (tool === 'opencode') planned.push(omp)
    return route.fallback()
  })
  await page.goto('/projects/default/connect')
  await page.locator('#cli-tool').click()
  await page.getByRole('option', { name: 'OpenCode', exact: true }).click()
  const search = page.getByRole('switch', { name: 'Stravia web search' })
  const image = page.getByRole('switch', { name: 'Stravia image generation' })
  const selection = () => planned.at(-1)
  await search.click()
  await expect.poll(selection).toEqual({ webSearch: true, imageGeneration: false })
  await image.click()
  await expect.poll(selection).toEqual({ webSearch: true, imageGeneration: true })
  await search.click()
  await expect.poll(selection).toEqual({ webSearch: false, imageGeneration: true })
  await image.click()
  await expect.poll(selection).toEqual({ webSearch: false, imageGeneration: false })
})

test('hidden page discards its preview and reveals again when visible', async ({ page }) => {
  await setup(page, [key('Personal')])
  let reveals = 0
  page.on('request', (request) => {
    if (new URL(request.url()).pathname.endsWith('/Personal/reveal')) reveals++
  })
  let plans = 0
  await page.route('**/api/v1/connect-clients/preview', (route) =>
    route.fulfill({ json: { data: { paths: [], preview: `Personal plan ${++plans}` } } }),
  )
  await page.goto('/projects/default/connect')
  await expect(page.getByText('Personal plan 1')).toBeVisible()
  const visibility = async (hidden: boolean) =>
    page.evaluate((value) => {
      Object.defineProperty(document, 'hidden', { configurable: true, value })
      document.dispatchEvent(new Event('visibilitychange'))
    }, hidden)
  await visibility(true)
  await expect(page.getByText('Personal plan 1')).toHaveCount(0)
  await visibility(false)
  await expect(page.getByText('Personal plan 2')).toBeVisible()
  expect(reveals).toBe(2)
})

for (const endpoint of ['preview', 'prompts'])
  test(`${endpoint} forbidden clears key and leaves a working retry`, async ({ page }) => {
    await captureAgentPrompt(page)
    await setup(page, [key('Selected')])
    let reveals = 0
    page.on('request', (request) => {
      if (new URL(request.url()).pathname.endsWith('/Selected/reveal')) reveals++
    })
    await page.route(
      `**/api/v1/connect-clients/${endpoint}`,
      (route) => route.fulfill({ status: 403, json: { code: 'forbidden', message: 'Access denied' } }),
      { times: 1 },
    )
    await page.goto('/projects/default/connect')
    if (endpoint === 'prompts') await confirmAgentPrompt(page)
    const retry = page.getByRole('button', { name: /Retry$/ })
    await expect(retry).toBeVisible()
    await expect(page.locator('pre')).toHaveCount(0)
    await retry.click()
    await expect(page.locator('pre')).toContainText('model_providers.stravia')
    await expect(retry).toHaveCount(0)
    expect(reveals).toBe(2)
  })

test('a rejected reveal keeps key selection available and shows retry progress', async ({ page }) => {
  await setup(page, [key('Blocked'), key('Allowed')])
  const retry = Promise.withResolvers<void>()
  let count = 0
  await page.route('**/api/v1/api-keys/Blocked/reveal?**', async (route) => {
    if (++count === 2) await retry.promise
    await route.fulfill({ status: 403, json: { message: 'Access denied', code: 'forbidden' } })
  })
  await page.route('**/api/v1/connect-clients/preview', (route) =>
    route.fulfill({ json: { data: { paths: [], preview: 'Accepted configuration' } } }),
  )
  await page.goto('/projects/default/connect')
  const select = page.locator('#cli-key')
  await select.click()
  await page.getByRole('option', { name: /Blocked/ }).click()
  const button = page.getByRole('button', { name: /Retry$/ })
  await button.click()
  await expect(button).toBeDisabled()
  await select.click()
  await page.getByRole('option', { name: /Allowed/ }).click()
  retry.resolve()
  await expect(page.getByText('Accepted configuration')).toBeVisible()
  await expect(button).toHaveCount(0)
})
