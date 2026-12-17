import { createContext } from 'svelte'
import type { ObservationContents } from '#lib/observation-contents.js'

/** Batch preview requests within one mounted logs workspace, never across projects. */
export const [getObservationContents, provideObservationContents] = createContext<ObservationContents>()
