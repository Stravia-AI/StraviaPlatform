import { authenticationRefresh, AuthenticationRefreshEvent } from '#lib/auth.js'
import { admin } from '#lib/admin-client.js'
import type { ContentsFetcher } from '#lib/observation-contents.js'
import type { ObservationWorkspaceApi, ObservationWorkspaceController } from '#lib/observation-workspace.js'

/** 每个挂载的工作区独占请求作用域；隐藏后保持中止状态，直到页面恢复可见。 */
export function observationRequests(projectId?: string) {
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
    interactionEvents: (id, query) => observations.interactionEvents(id, query, projectId, controller.signal),
    clientError: (kind, id) => observations.clientError(kind, id, projectId, controller.signal),
    upstreamError: (id) => observations.upstreamError(id, projectId, controller.signal),
  }
  const contents: ContentsFetcher = (ids, etag, onReplay) =>
    observations.contents(ids, etag, projectId, onReplay, controller.signal)
  return {
    api,
    contents,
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
