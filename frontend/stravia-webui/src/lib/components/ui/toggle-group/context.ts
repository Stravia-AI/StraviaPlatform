import { createContext } from 'svelte'
import type { ToggleVariants } from '#lib/components/ui/toggle/index.js'

/** Shared item appearance for the nearest toggle group. Read only inside a group. */
export const [getToggleGroupCtx, setToggleGroupCtx] = createContext<ToggleVariants & { spacing: number }>()
