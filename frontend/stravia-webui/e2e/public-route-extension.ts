import type { WebUiExtensionRegistry } from '../src/lib/extensions/registry.js'

export function registerBuildExtensions(registry: WebUiExtensionRegistry): void {
  const failures = {
    error: new Error('Module unavailable'),
    http: Object.assign(new Error('private response'), { status: 503 }),
    url: new TypeError('Failed to fetch module: /chunk.js?param=private-query'),
    unknown: null,
  }
  registry.register({
    id: 'module-load-test',
    publicRoutes: Object.entries(failures).map(([id, error]) => ({
      id,
      pattern: `/broken/${id}`,
      matchPrefix: id === 'error',
      // eslint-disable-next-line @typescript-eslint/prefer-promise-reject-errors -- 模拟外部模块以非 Error 值拒绝加载。
      load: () => Promise.reject(error),
    })),
  })
}
