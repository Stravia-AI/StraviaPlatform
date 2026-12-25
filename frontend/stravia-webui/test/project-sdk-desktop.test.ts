import { expect, test } from 'bun:test'

test('the desktop SDK reads the native session, uses loopback, and omits browser credentials', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window')
  const originalFetch = globalThis.fetch
  const session = crypto.randomUUID()
  Object.defineProperty(globalThis, 'window', {
    configurable: true,
    value: {
      __TAURI_INTERNALS__: {
        invoke(command: string) {
          if (command === 'get_server_port') return Promise.resolve(18473)
          if (command === 'get_admin_session') return Promise.resolve({ access_token: session })
          throw new Error(`Unexpected native command: ${command}`)
        },
      },
    },
  })
  try {
    // auth.ts 在模块加载时检测宿主，必须先安装桌面环境。
    const { admin } = await import('../src/lib/admin-client')
    globalThis.fetch = Object.assign(
      (input: RequestInfo | URL, init?: RequestInit) => {
        const url = input instanceof Request ? input.url : String(input)
        expect(url).toBe('http://127.0.0.1:18473/api/v1/projects')
        expect(init?.credentials).toBe('omit')
        expect(new Headers(init?.headers).get('Authorization') === `Bearer ${session}`).toBeTrue()
        return Promise.resolve(Response.json({ data: { items: [{ id: 'team', icon: 'orbit' }], total: 1 } }))
      },
      { preconnect: originalFetch.preconnect },
    )
    expect((await admin.projects.list()).map((p) => p.id)).toEqual(['team'])
  } finally {
    globalThis.fetch = originalFetch
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow)
    else Reflect.deleteProperty(globalThis, 'window')
  }
})
