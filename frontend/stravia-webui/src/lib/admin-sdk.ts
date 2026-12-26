import { authenticatedFetch, decodeAdmin } from '#lib/auth.js'
import { createClient } from '#lib/generated/admin/client/index.js'

// SDK 用绝对 URL 构造 Request。网络地址只由 auth.ts 决定，绝不向文档提供的主机发送凭据。
const origin = 'https://stravia.invalid'

async function send(input: RequestInfo | URL, init?: RequestInit, onReplay?: () => void): Promise<Response> {
  const request = input instanceof Request && !init ? input : new Request(input, init)
  const url = new URL(request.url)
  if (url.origin !== origin) throw new Error('Invalid admin operation URL')
  const { method, headers, signal } = request
  const write = method !== 'GET' && method !== 'HEAD'
  if (write) headers.set('X-Stravia-CSRF', '1')
  // 401 刷新后需原样重发 JSON，不能把只能消费一次的流传给 authenticatedFetch。
  const binary = ['application/wasm', 'application/zstd'].includes(headers.get('content-type') ?? '')
  const body = request.body ? (binary ? await request.arrayBuffer() : await request.text()) : undefined
  // 重置只能用相同 request_id 显式核对，禁止身份刷新自动重放。
  const reset = method === 'POST' && /^\/provider-allowances\/[^/]+\/reset$/.test(url.pathname)
  // 审批页自行恢复会话并保留登录回跳；决定必须由用户再次点击，不能自动重发。
  const approval =
    /^\/cli\/v2\/approvals\/[^/]+$/.test(url.pathname) && (method === 'POST' || !url.pathname.endsWith('/pending'))
  const diagnosticWrite =
    (method === 'POST' &&
      /^\/observations\/(interactions|rejections|platform-errors)\/[^/]+\/debug-bundle-tickets$/.test(url.pathname)) ||
    (method === 'DELETE' && ['/observations/debug', '/observations/history'].includes(url.pathname)) ||
    (method === 'PUT' && url.pathname === '/performance/recording')
  const instanceWrite =
    write &&
    /^\/(?:settings\/[^/]+|settings\/outbound-proxy\/(?:system|probe)|updates(?:\/(?:check|notes|channel|skipped-version))?|system\/extensions)$/.test(
      url.pathname,
    )
  const response = await authenticatedFetch(
    url.pathname + url.search,
    { method, headers, signal, body, cache: request.cache },
    approval ? false : reset || diagnosticWrite || instanceWrite ? 'renew-only' : true,
    onReplay,
  )
  if (url.pathname === '/observations/contents' && response.status === 304) return response
  if (!response.ok && (diagnosticWrite || url.pathname.startsWith('/performance/'))) {
    const error: unknown = await response.json().catch(() => null)
    const state = error && typeof error === 'object' && 'commit_state' in error ? error.commit_state : undefined
    throw Object.assign(new Error('Diagnostic request failed'), {
      status: response.status,
      code: 'observation_unavailable',
      commit_state: state,
    })
  }
  if (url.pathname.startsWith('/observations/') && !response.ok) {
    // 由拥有请求的工作区按代次处理拒绝，不能广播给后来挂载的项目。
    // 观测读取只用状态决定恢复动作。错误正文可能含未脱敏的上游片段。
    throw Object.assign(new Error('Observation request failed'), {
      status: response.status,
      code: 'observation_unavailable',
    })
  }
  if (!response.ok) await decodeAdmin<never>(response)
  return response
}

// CR 本身就是合法的行尾，不等下一块；只有跨块 CRLF 的 LF 需要跳过。
export function joinEventLines(body: ReadableStream<Uint8Array>) {
  let skipLF = false
  return body.pipeThrough(
    new TransformStream<Uint8Array, Uint8Array>({
      transform(chunk, controller) {
        if (!chunk.length) return
        if (skipLF && chunk[0] === 10) chunk = chunk.subarray(1)
        skipLF = chunk.at(-1) === 13
        if (skipLF) chunk = chunk.subarray(0, -1)
        if (chunk.length) controller.enqueue(chunk)
        if (skipLF) controller.enqueue(Uint8Array.of(10))
      },
    }),
  )
}

// 只在本地 fetch 闭包传递重放通知，不向服务端发送工作区状态。
export function observationFetch(onReplay: () => void) {
  return Object.assign((input: RequestInfo | URL, init?: RequestInit) => send(input, init, onReplay), {
    preconnect: fetch.preconnect,
  })
}

export const adminSdk = {
  client: createClient({ baseUrl: origin, fetch: Object.assign(send, { preconnect: fetch.preconnect }) }),
  throwOnError: true,
} as const
