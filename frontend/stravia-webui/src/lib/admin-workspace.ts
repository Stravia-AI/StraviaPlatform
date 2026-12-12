/** App-relative URL for a trusted global task path (empty for overview). */
export function adminPath(task = ''): string {
  return task ? '/admin/' + task : '/admin'
}

/** Only alias existing global editors. Project management has its own routes. */
const resources =
  /^\/admin(\/(?:providers|models|workers|api-keys|allowances|stats|logs|settings|vendor-plugins|web-search|media-generation|media-understanding|reversible-redaction|ext)(?:\/.*)?)$/

/** Resolve a global pathname to its existing editor, including the provider allowance matrix. */
export function adminResource(pathname: string): string | undefined {
  if (pathname === adminPath('providers/allowances')) return '/allowances'
  return resources.exec(pathname)?.[1]
}

/** Carry a task only across global hops. Never derive a project from an admin resource ID. */
export function projectReturn(
  from: Pick<URL, 'pathname' | 'search' | 'hash'>,
  previous: string | undefined,
): string | undefined {
  if (from.pathname.startsWith('/projects/')) return from.pathname + from.search + from.hash
  if (from.pathname === '/admin' || from.pathname.startsWith('/admin/')) return previous
  return undefined
}
