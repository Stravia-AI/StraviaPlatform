import ImagesIcon from '@lucide/svelte/icons/images'
import ImagePlusIcon from '@lucide/svelte/icons/image-plus'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import SearchCheckIcon from '@lucide/svelte/icons/search-check'
import * as m from '#lib/paraglide/messages.js'

/** Existing global editors, in project capability order. Paths are relative to the admin workspace. */
export const featureTemplates = [
  { href: '/web-search', label: m.app_shell_nav_web_search, icon: SearchCheckIcon },
  { href: '/media-understanding', label: m.app_shell_nav_media_understanding, icon: ImagesIcon, beta: true },
  { href: '/media-generation', label: m.app_shell_nav_media_generation, icon: ImagePlusIcon, beta: true },
  { href: '/reversible-redaction', label: m.reversible_redaction_title, icon: KeyRoundIcon },
] as const
