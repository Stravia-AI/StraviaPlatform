import { getContext, setContext } from 'svelte'
import { SvelteMap } from 'svelte/reactivity'

const key = Symbol('settings-section-index')
type SectionIndex = SvelteMap<string, { title: string; heading: HTMLHeadingElement }>

/** Register a page-local index of mounted headings, including host and extension sections. */
export function provideSettingsSections(): SectionIndex {
  return setContext(key, new SvelteMap())
}

/** Outside system settings, sections render normally without a jump menu. */
export function useSettingsSections(): SectionIndex | undefined {
  return getContext(key)
}
