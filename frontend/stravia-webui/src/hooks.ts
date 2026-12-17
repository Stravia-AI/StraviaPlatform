import type { Reroute } from '@sveltejs/kit/hooks'
import { adminResource } from '#lib/admin-workspace.js'

export const reroute: Reroute = ({ url }) => adminResource(url.pathname)
