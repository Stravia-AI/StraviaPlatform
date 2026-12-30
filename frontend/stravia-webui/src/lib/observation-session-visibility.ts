import { authenticationRefresh, AuthenticationRefreshEvent } from '#lib/auth.js'
import { admin } from '#lib/admin-client.js'
import type { ContentsFetcher } from '#lib/observation-contents.js'
import type { ObservationWorkspaceApi, ObservationWorkspaceController } from '#lib/observation-workspace.js'

/** 每个挂载的工作区独占请求作用域；隐藏后保持中止状态，直到页面恢复可见。 */
export function observationRequests(projectId?: string, filter?: () => string) {
  const scope = () => {
    const selected = filter?.()
    return projectId ?? (selected === 'all' ? undefined : selected)
  }
  const observations = admin.observations
  let controller = new AbortController()
  // 全局页的项目来自筛选条件，只有项目路由可覆盖它。
  const scoped = <T extends { project_id?: string }>(query: T) =>
    projectId === undefined ? query : { ...query, project_id: projectId }
  const api: ObservationWorkspaceApi = {
    forest: (query) => observations.forest(scoped(query), controller.signal),
    changes: (query) =>
      observations.changes(
        projectId === undefined ? query : { ...query, filters: scoped(query.filters) },
        controller.signal,
      ),
    clientErrors: (query) => observations.clientErrors(scoped(query), controller.signal),
    upstreamErrors: (query) => observations.upstreamErrors(scoped(query), controller.signal),
    interaction: (id, query = {}) => observations.interaction(id, scoped(query), controller.signal),
    interactionEvents: (id, query) => observations.interactionEvents(id, query, scope(), controller.signal),
    clientError: (kind, id) => observations.clientError(kind, id, scope(), controller.signal),
    upstreamError: (id) => observations.upstreamError(id, scope(), controller.signal),
  }
  const contents: ContentsFetcher = (interactionIds, ids, etag, onReplay) =>
    observations.contents(interactionIds, ids, etag, scope(), onReplay, controller.signal)
  return {
    api,
    contents,
    scope,
    get signal() {
      return controller.signal
    },
    abort() {
      controller.abort()
    },
    resume() {
      if (controller.signal.aborted) controller = new AbortController()
    },
  }
}

/** 每次选择或关闭都使旧票据失效，即使重新选中相同操作。 */
export function platformErrorSelection() {
  let generation = 0
  return (id: string | null) => {
    const epoch = ++generation
    return id === null ? null : { id, current: () => generation === epoch }
  }
}

// QueryClient 跨挂载存在，局部从零开始的代次会命中旧身份的 fresh 缓存。
let diagnosticEpoch = 0

/** 诊断面板与工作区共用隐藏/恢复边界；续期跨代时只重新读取，不重派写入或下载。 */
export function bindDiagnosticVisibility(
  requests: { abort(): void; resume(): void },
  visible: (ready: boolean, authEpoch: number, retry?: () => void) => void,
  page: EventTarget & { readonly hidden: boolean } = document,
) {
  let epoch = 0
  const publish = (ready: boolean) => visible(ready, ++diagnosticEpoch)
  const unbind = bindObservationVisibility(
    {
      clearSensitive() {
        epoch++
        publish(false)
      },
      start() {
        epoch++
        publish(true)
        return Promise.resolve()
      },
      async refreshAuthentication(renewal) {
        const current = ++epoch
        requests.abort()
        publish(false)
        // 续期失败时不重放请求；显式重试必须拿到新的 signal。
        const ready = await renewal.catch(() => false)
        if (current !== epoch || page.hidden) return
        requests.resume()
        if (ready) publish(true)
        else {
          // 不自动重放失败的读取；手动重试和页面重新可见均可恢复，旧代次的重试无效。
          visible(false, ++diagnosticEpoch, () => {
            if (current !== epoch || page.hidden) return
            epoch++
            publish(true)
          })
        }
      },
    },
    page,
    requests,
  )
  return () => {
    epoch++
    unbind()
  }
}

/** 隐藏期间只失效，不让迟到的认证刷新重新发起读取或订阅。 */
export function bindObservationVisibility(
  workspace: Pick<ObservationWorkspaceController, 'clearSensitive' | 'start' | 'refreshAuthentication'>,
  page: EventTarget & { readonly hidden: boolean },
  requests: { abort(): void; resume(): void },
): () => void {
  function hide() {
    requests.abort()
    workspace.clearSensitive()
  }
  function visibility() {
    if (page.hidden) return hide()
    requests.resume()
    void workspace.start()
  }

  function refresh(event: Event) {
    if (!(event instanceof AuthenticationRefreshEvent)) return
    if (page.hidden) hide()
    else void workspace.refreshAuthentication(event.renewal)
  }

  page.addEventListener('visibilitychange', visibility)
  authenticationRefresh.addEventListener('start', refresh)
  visibility()
  return () => {
    page.removeEventListener('visibilitychange', visibility)
    authenticationRefresh.removeEventListener('start', refresh)
    requests.abort()
  }
}
