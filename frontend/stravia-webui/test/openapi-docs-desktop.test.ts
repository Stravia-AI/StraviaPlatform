import { expect, test } from 'bun:test'

import type { DesktopPortState } from '../src/lib/desktop-client.js'

function portState(currentPort: number): DesktopPortState {
  return {
    currentPort,
    fixedPort: currentPort,
    mode: 'fixed',
    externalAccess: false,
    bindingFailure: null,
    ownerLookup: 'notApplicable',
    owners: [],
    configError: null,
    candidatePort: null,
    candidateError: null,
  }
}

interface Deferred<T> {
  promise: Promise<T>
  resolve: (value: T) => void
  reject: (reason?: unknown) => void
}

function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void
  let reject!: (reason?: unknown) => void
  const promise = new Promise<T>((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

async function expectRejectsMessage(work: () => Promise<unknown>, expected: string): Promise<void> {
  let caught: unknown
  try {
    await work()
  } catch (error) {
    caught = error
  }
  expect(caught).toBeInstanceOf(Error)
  expect((caught as Error).message).toBe(expected)
}

test('desktop OpenAPI docs URLs and apiBase validate ports, preserve cache on fresh errors, and guard stale reads', async () => {
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window')
  let activePort = 0
  let getServerPortCalls = 0
  let nextGetServerPort: (() => Promise<number>) | undefined
  let nextGetPortState: (() => Promise<DesktopPortState>) | undefined
  let nextSetFixedPort: ((port: number) => Promise<DesktopPortState>) | undefined

  Object.defineProperty(globalThis, 'window', {
    configurable: true,
    value: {
      location: { origin: 'tauri://localhost' },
      __TAURI_INTERNALS__: {
        invoke(command: string, args?: { port?: number }) {
          if (command === 'get_server_port') {
            getServerPortCalls++
            if (nextGetServerPort) {
              const handler = nextGetServerPort
              nextGetServerPort = undefined
              return handler()
            }
            return Promise.resolve(activePort)
          }
          if (command === 'get_desktop_port_state') {
            if (nextGetPortState) {
              const handler = nextGetPortState
              nextGetPortState = undefined
              return handler()
            }
            return Promise.resolve(portState(activePort))
          }
          if (command === 'set_desktop_fixed_port') {
            const target = args?.port ?? activePort
            if (nextSetFixedPort) {
              const handler = nextSetFixedPort
              nextSetFixedPort = undefined
              return handler(target)
            }
            activePort = target
            return Promise.resolve(portState(activePort))
          }
          if (command === 'recheck_desktop_fixed_port') {
            activePort = 24568
            return Promise.resolve(portState(activePort))
          }
          throw new Error(`Unexpected native command: ${command}`)
        },
      },
    },
  })

  try {
    // auth.ts 在模块加载时检测宿主，必须先安装桌面环境。
    const { apiBase, syncDesktopServerPort } = await import('../src/lib/auth.js')
    const { getDesktopPortState, recheckDesktopFixedPort, setDesktopFixedPort } =
      await import('../src/lib/desktop-client.js')
    const { initialOpenApiDocsUrls, resolveOpenApiDocsUrls } = await import('../src/lib/openapi-docs.js')

    expect(initialOpenApiDocsUrls()).toBeNull()

    // (a) 首次加载返回端口 0 或非法端口必须拒绝且不写入缓存，后续恢复合法端口可正常加载。
    await expectRejectsMessage(() => apiBase(), 'Invalid desktop server port: 0')
    expect(syncDesktopServerPort(0)).toBeFalse()
    expect(syncDesktopServerPort(-1)).toBeFalse()
    expect(syncDesktopServerPort(65536)).toBeFalse()
    expect(syncDesktopServerPort(18473.5)).toBeFalse()

    activePort = 18473
    expect(await apiBase()).toBe('http://127.0.0.1:18473/api/v1')
    expect(await apiBase()).toBe('http://127.0.0.1:18473/api/v1')
    const callsAfterInitialLoad = getServerPortCalls

    // 非法端口同步或 fresh 探测返回 0 均不得污染已有合法缓存。
    expect(syncDesktopServerPort(0)).toBeFalse()
    nextGetServerPort = () => Promise.resolve(0)
    await expectRejectsMessage(() => resolveOpenApiDocsUrls(), 'Invalid desktop server port: 0')
    expect(await apiBase()).toBe('http://127.0.0.1:18473/api/v1')

    // (b) fresh 探测进行中与失败时，均保留已有有效缓存且不拖垮并发普通 apiBase() 调用。
    const failingFresh = deferred<number>()
    nextGetServerPort = () => failingFresh.promise
    const freshPromise = resolveOpenApiDocsUrls()
    expect(await apiBase()).toBe('http://127.0.0.1:18473/api/v1')
    failingFresh.reject(new Error('temporary IPC failure'))
    await expectRejectsMessage(() => freshPromise, 'temporary IPC failure')
    expect(await apiBase()).toBe('http://127.0.0.1:18473/api/v1')
    expect(getServerPortCalls).toBe(callsAfterInitialLoad + 2)

    // 正常切换固定端口与回退重检均同步更新 apiBase() 与 OpenAPI URL。
    await setDesktopFixedPort(24567)
    expect(await apiBase()).toBe('http://127.0.0.1:24567/api/v1')
    expect(await resolveOpenApiDocsUrls()).toEqual({
      interactiveDocsUrl: 'http://127.0.0.1:24567/api/v1/docs',
      specJsonUrl: 'http://127.0.0.1:24567/api/v1/openapi.json',
    })

    await recheckDesktopFixedPort()
    expect(await apiBase()).toBe('http://127.0.0.1:24568/api/v1')

    // (c1) 慢返回的 fresh get_server_port 探测不会用旧端口覆盖期间已同步的新端口，且返回最新已提交端口。
    const staleFresh = deferred<number>()
    nextGetServerPort = () => staleFresh.promise
    const staleFreshPromise = resolveOpenApiDocsUrls()
    await setDesktopFixedPort(25678)
    staleFresh.resolve(24568)
    expect(await staleFreshPromise).toEqual({
      interactiveDocsUrl: 'http://127.0.0.1:25678/api/v1/docs',
      specJsonUrl: 'http://127.0.0.1:25678/api/v1/openapi.json',
    })
    expect(await apiBase()).toBe('http://127.0.0.1:25678/api/v1')

    // (c2) 慢返回的 500ms getDesktopPortState 轮询不会覆盖后来已确认的新端口。
    const stalePoll = deferred<DesktopPortState>()
    nextGetPortState = () => stalePoll.promise
    const pollPromise = getDesktopPortState()
    await setDesktopFixedPort(26789)
    stalePoll.resolve(portState(25678))
    await pollPromise
    expect(await apiBase()).toBe('http://127.0.0.1:26789/api/v1')

    // (c3) 写入进行中若并发轮询先返回切换前旧端口，写入完成时仍以新端口为准。
    const slowWrite = deferred<DesktopPortState>()
    nextSetFixedPort = () => slowWrite.promise
    const writePromise = setDesktopFixedPort(27890)
    nextGetPortState = () => Promise.resolve(portState(26789))
    await getDesktopPortState()
    activePort = 27890
    slowWrite.resolve(portState(27890))
    await writePromise
    expect(await apiBase()).toBe('http://127.0.0.1:27890/api/v1')
  } finally {
    if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow)
    else Reflect.deleteProperty(globalThis, 'window')
  }
})
