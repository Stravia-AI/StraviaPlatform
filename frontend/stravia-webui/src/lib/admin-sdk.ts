import { authenticatedFetch, decodeAdmin } from '#lib/auth.js'
import { createClient } from '#lib/generated/admin/client/index.js'

// SDK 用绝对 URL 构造 Request。网络地址只由 auth.ts 决定，绝不向文档提供的主机发送凭据。
const origin = 'https://stravia.invalid'

async function send(input: RequestInfo | URL, init?: RequestInit): Promise<Response> {
  const request = input instanceof Request && !init ? input : new Request(input, init)
  const url = new URL(request.url)
  if (url.origin !== origin) throw new Error('Invalid admin operation URL')
  const { method, headers, signal } = request
  if (method !== 'GET' && method !== 'HEAD') headers.set('X-Stravia-CSRF', '1')
  // 401 刷新后需原样重发 JSON，不能把只能消费一次的流传给 authenticatedFetch。
  const binary = ['application/wasm', 'application/zstd'].includes(headers.get('content-type') ?? '')
  const body = request.body ? (binary ? await request.arrayBuffer() : await request.text()) : undefined
  // 重置只能用相同 request_id 显式核对，禁止身份刷新自动重放。
  const reset = method === 'POST' && /^\/provider-allowances\/[^/]+\/reset$/.test(url.pathname)
  // 审批页自行恢复会话并保留登录回跳；决定必须由用户再次点击，不能自动重发。
  const approval =
    /^\/cli\/v2\/approvals\/[^/]+$/.test(url.pathname) && (method === 'POST' || !url.pathname.endsWith('/pending'))
  const response = await authenticatedFetch(
    url.pathname + url.search,
    { method, headers, signal, body, cache: request.cache },
    !reset && !approval,
  )
  if (!response.ok) await decodeAdmin<never>(response)
  return response
}

export const adminSdk = {
  client: createClient({ baseUrl: origin, fetch: Object.assign(send, { preconnect: fetch.preconnect }) }),
  throwOnError: true,
} as const
