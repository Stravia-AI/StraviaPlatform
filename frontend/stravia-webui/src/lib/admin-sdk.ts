import { authenticatedFetch, decodeAdmin } from '#lib/auth.js'
import { createClient } from '#lib/generated/admin/client/index.js'
import { row, validEnvelope, validReceipt } from './response-checks.js'
import * as m from '#lib/paraglide/messages.js'

// SDK 用绝对 URL 构造 Request。网络地址只由 auth.ts 决定，绝不向文档提供的主机发送凭据。
const origin = 'https://stravia.invalid'

async function send(input: RequestInfo | URL, init?: RequestInit, onReplay?: () => void): Promise<Response> {
  const request = input instanceof Request && !init ? input : new Request(input, init)
  const url = new URL(request.url)
  if (url.origin !== origin) throw new Error('Invalid admin operation URL')
  const { method, headers, signal } = request
  const write = method !== 'GET' && method !== 'HEAD'
  if (write) headers.set('X-Stravia-CSRF', '1')
  // 对齐管理端传输的二进制与 JSON 请求体。
  const binary = ['application/wasm', 'application/zstd'].includes(headers.get('content-type') ?? '')
  const body = request.body ? (binary ? await request.arrayBuffer() : await request.text()) : undefined
  // 审批页自行恢复会话并保留登录回跳；决定必须由用户再次点击，不能自动重发。
  const approval =
    /^\/cli\/v2\/approvals\/[^/]+$/.test(url.pathname) && (method === 'POST' || !url.pathname.endsWith('/pending'))
  const diagnosticWrite =
    (method === 'POST' &&
      /^\/observations\/(interactions|rejections|platform-errors)\/[^/]+\/debug-bundle-tickets$/.test(url.pathname)) ||
    (method === 'DELETE' && ['/observations/debug', '/observations/history'].includes(url.pathname)) ||
    (method === 'PUT' && url.pathname === '/performance/recording')
  // 即使会话续期成功，也不能推断服务端尚未执行写操作。
  const response = await authenticatedFetch(
    url.pathname + url.search,
    { method, headers, signal, body, cache: request.cache },
    approval ? false : write ? 'renew-only' : true,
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

// SDK 默认返回 { data }。仅按生成的操作模板区分裸回执与可空数据，不匹配展开后的用户输入。
const bareReceipts = new Map([
  ['GET /status', 'status'],
  ['GET /capabilities', 'capabilities'],
  ['GET /instance-window', 'version'],
  ['GET /performance/timeline', 'traceEvents'],
  ['GET /cli/v2/catalog', 'commands'],
  ['POST /cli/v2/approvals', 'id'],
  ['GET /cli/v2/approvals/pending', 'pending'],
  ['GET /cli/v2/approvals/{id}', 'id'],
  ['GET /cli/v2/approvals/{id}/status', 'status'],
  ['PUT /account/preferences', 'ok'],
  ['DELETE /api-keys/{api_key_id}', 'ok'],
  ['DELETE /projects/{project_id}', 'ok'],
  ['DELETE /projects/{project_id}/redaction/custom-rules/{rule_id}', 'ok'],
  ['DELETE /reversible-redaction/custom-rules/{id}', 'ok'],
])
const nullableData = new Set([
  'GET /account/preferences/background',
  'GET /stats/runtime-resources',
  'GET /provider-allowances/{provider_id}',
  'POST /models/actions/unbind',
  'DELETE /plugin-sources/{source_id}',
  'DELETE /vendor-plugins/{vendor_id}',
])

// 只有这些操作的成功数据本身包含提交态，不能把部分保存当作完整成功。
const connectionReceipts = new Set([
  'POST /providers/actions/create-oauth',
  'PATCH /providers/{provider_id}/oauth',
  'POST /providers/{provider_id}/connect-copy',
  'GET /providers/{provider_id}/copies/{request_id}',
])

function validResponse(operation: string, value: unknown) {
  if (connectionReceipts.has(operation)) {
    if (!validReceipt(value) || !row(value.data)) return false
    const { commit_state, ...receipt } = value.data
    if (!validReceipt(receipt) || !row(receipt.provider) || typeof receipt.provider.id !== 'string') return false
    if (
      commit_state !== 'committed' &&
      !(operation === 'PATCH /providers/{provider_id}/oauth' && commit_state === 'partial')
    )
      return false
    if (operation === 'POST /providers/{provider_id}/connect-copy')
      return typeof receipt.request_id === 'string' && typeof receipt.published === 'boolean'
    if (operation === 'GET /providers/{provider_id}/copies/{request_id}') return typeof receipt.request_id === 'string'
    return receipt.provider_id === receipt.provider.id && typeof receipt.session_id === 'string'
  }
  const field = bareReceipts.get(operation)
  if (field) {
    if (!validReceipt(value) || 'data' in value) return false
    return field === 'ok' ? value.ok === true : Object.hasOwn(value, field)
  }
  if (operation === 'GET /provider-allowances/{provider_id}' && validReceipt(value) && !Object.keys(value).length)
    return true
  if (!validEnvelope(value)) return false
  return value.data === null ? nullableData.has(operation) : typeof value.data === 'object'
}

const client = createClient({
  baseUrl: origin,
  parseAs: 'json',
  fetch: Object.assign(send, { preconnect: fetch.preconnect }),
})
client.interceptors.response.use((response, request, options) => {
  if (!response.ok || request.method === 'HEAD' || response.status === 204 || options.parseAs !== 'json')
    return response
  const operation = `${request.method} ${options.url}`
  if (operation === 'GET /performance/snapshot') {
    options.parseAs = 'text'
    return response
  }
  // 生成客户端对 Content-Length: 0 跳过 responseValidator，必须在这里拒绝。
  if (response.headers.get('Content-Length') === '0') throw new SyntaxError(m.frontend_error_invalid_admin_json())
  const validate = options.responseValidator
  options.responseValidator = async (value) => {
    if (!validResponse(operation, value)) throw new SyntaxError(m.frontend_error_invalid_admin_json())
    return validate?.(value)
  }
  return response
})

export const adminSdk = { client, throwOnError: true } as const
