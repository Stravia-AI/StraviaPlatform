import { localeState, type Locale } from '#lib/localization.svelte.js'

export type HostLocale = Locale
export const hostI18n = {
  getLocale: (): HostLocale => localeState.current,
  setLocale: (locale: HostLocale): void => {
    localeState.set(locale)
  },
  state: {
    get current(): HostLocale {
      return localeState.current
    },
  },
} as const
