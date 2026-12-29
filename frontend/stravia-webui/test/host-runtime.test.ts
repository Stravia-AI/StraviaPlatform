import { expect, mock, test } from 'bun:test'
import type { HostLocale } from '#host/i18n'

// Bun runs these adapters without the SvelteKit virtual modules or rune compiler.
await mock.module('$app/navigation', () => ({ beforeNavigate: mock(), goto: mock() }))
await mock.module('$app/paths', () => ({ resolve: mock() }))
const localeState = {
  current: 'en-US' as HostLocale,
  set(locale: HostLocale) {
    this.current = locale
  },
}
await mock.module('#lib/localization.svelte.js', () => ({ localeState }))

const { hostI18n } = await import('#host/i18n')
const { DraftBaseline, now, resolveExtensionHref } = await import('#host/runtime')

test('host shares the reactive UI clock', async () => {
  const clock = await import('@dawnroof/ui/utils/clock')
  expect(now).toBe(clock.now)
})

test('host locale writes and both readers share the application locale', () => {
  hostI18n.setLocale('zh-CN')
  expect(localeState.current).toBe('zh-CN')
  expect(hostI18n.getLocale()).toBe('zh-CN')
  localeState.set('en-US')
  expect(hostI18n.state.current).toBe('en-US')
})

test('host exports the application draft baseline', async () => {
  const drafts = await import('#lib/draft-guard.svelte.js')
  expect(DraftBaseline).toBe(drafts.DraftBaseline)
})

test('extension links use the admin base and merge encoded query values before the fragment', () => {
  expect(resolveExtensionHref('/ext/items')).toBe('/admin/ext/items')
  expect(resolveExtensionHref('/ext/items?keep=1&q=old#list', { q: 'a & b' })).toBe(
    '/admin/ext/items?keep=1&q=a+%26+b#list',
  )
})
