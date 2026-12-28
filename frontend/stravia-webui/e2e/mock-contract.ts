import type { Page, Request, Route } from '@playwright/test'
import * as sdk from '../src/lib/generated/admin/sdk.gen'

// 让生成的 OpenAPI 操作把 HTTP 方法和路径模板交给记录器，不发送请求，也不维护第二份路由表。
const record =
  (method: string) =>
  ({ url }: { url: string }) => ({ method, url })
const client = {
  get: record('GET'),
  post: record('POST'),
  put: record('PUT'),
  patch: record('PATCH'),
  delete: record('DELETE'),
  sse: { get: record('GET') },
}
const operations = (Object.keys(sdk) as (keyof typeof sdk)[])
  .map((name) => {
    const operation = sdk[name] as unknown as (options: { client: typeof client }) => { method: string; url: string }
    const { method, url } = operation({ client })
    const parts = url.split('/')
    // 优先匹配字面路径（例如 /cli/v2/approvals/pending），再匹配参数模板。
    return { name, method, url, parts, params: parts.filter((part) => part.startsWith('{')).length }
  })
  .sort((a, b) => a.params - b.params)

function object(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

export async function checkMock(method: string, path: string, json?: () => Promise<unknown>) {
  // 首启、浏览器会话、CLI 设备与图标资源不在管理 SDK 中。
  if (/^\/(auth|setup|startup)(\/|$)|^\/cli\/(?!v2\/)|^\/catalog\/providers\/[^/]+\/logo$/.test(path)) return
  // 一次性 ZIP 下载由浏览器直接发起，不在 JSON SDK 中。
  if (method === 'GET' && /^\/observations\/debug-bundles\/[a-f0-9]{64}$/.test(path)) return
  const parts = path.split('/')
  const operation = operations.find(
    (op) =>
      op.method === method &&
      op.parts.length === parts.length &&
      op.parts.every((part, i) => (part.startsWith('{') ? parts[i] !== '' : part === parts[i])),
  )
  if (!operation) throw new Error(`Unknown OpenAPI mock route: ${method} /${parts[1]} (${parts.length - 1} segments)`)
  if (!json) return
  const invalid = (field: string): never => {
    throw new Error(`Invalid OpenAPI mock: ${method} ${operation.url} at ${field}`)
  }
  // 局部 UI 桩只提供所需投影；守住共享的分页、项目标识和状态字段，完整默认值由生成类型检查。
  const project = (value: unknown) => {
    if (!object(value) || typeof value.id !== 'string' || typeof value.name !== 'string') invalid('project.id/name')
    else if ('feature_overrides' in value && !object(value.feature_overrides)) invalid('project.feature_overrides')
  }
  switch (operation.name) {
    case 'projectList':
    case 'apiKeyList':
    case 'providerList':
    case 'routeList':
    case 'vendorList':
    case 'workerList': {
      const body = await json()
      if (!object(body) || !object(body.data)) return invalid('data')
      const { items, total } = body.data
      if (!Array.isArray(items)) return invalid('data.items')
      if (!Number.isSafeInteger(total) || Number(total) < 0) invalid('data.total')
      if (operation.name === 'projectList') items.forEach(project)
      break
    }
    case 'projectGet': {
      const body = await json()
      project(object(body) && body.data)
      break
    }
    case 'systemStatus': {
      const body = await json()
      if (!object(body) || typeof body.status !== 'string' || typeof body.version !== 'string')
        invalid('status/version')
      break
    }
  }
}

export function guardMocks(page: Page) {
  // Chromium 在跳转或关闭页面时会释放响应体。JSON 桩在交给浏览器之前校验，
  // 不让异步 response.json() 与下一次导航争用，也不忽略导航时发生的契约错误。
  const checked = new WeakSet<Request>()
  const wrapped = new WeakSet<Route>()
  type Handler = Parameters<Page['route']>[1]
  const handlers = new WeakMap<Handler, Handler>()
  const register = page.route.bind(page)
  const unregister = page.unroute.bind(page)
  page.route = (url, handler, options) => {
    const guarded: Handler =
      handlers.get(handler) ??
      ((route, request) => {
        const { pathname } = new URL(request.url())
        if (pathname.startsWith('/api/v1/') && !wrapped.has(route)) {
          wrapped.add(route)
          const fulfill = route.fulfill.bind(route)
          route.fulfill = async (response) => {
            if (response?.json !== undefined) {
              const status = response.status ?? response.response?.status() ?? 200
              await checkMock(
                request.method(),
                pathname.slice('/api/v1'.length),
                status >= 200 && status < 300 ? () => Promise.resolve(response.json) : undefined,
              )
              checked.add(request)
            }
            return fulfill(response)
          }
        }
        return handler(route, request)
      })
    handlers.set(handler, guarded)
    return register(url, guarded, options)
  }
  page.unroute = (url, handler) => unregister(url, handler && (handlers.get(handler) ?? handler))

  // 仍校验提前注册的处理器、原始 body 和文件响应。
  page.on('response', async (response) => {
    if (checked.has(response.request())) return
    const { pathname } = new URL(response.url())
    if (!pathname.startsWith('/api/v1/')) return
    // 仅在需要检查字段时读取成功响应；即便桩忘设 JSON 头也不能绕过检查。
    await checkMock(
      response.request().method(),
      pathname.slice('/api/v1'.length),
      response.ok() ? () => response.json() : undefined,
    )
  })
}
