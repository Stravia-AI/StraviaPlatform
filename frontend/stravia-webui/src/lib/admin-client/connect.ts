import { adminSdk } from '#lib/admin-sdk.js'
import * as snapshot from '#lib/media-snapshot.js'
import { connectClientsPreview, connectClientsOmpOptions, connectClientsPrompts } from '#lib/generated/admin/index.js'
import type { ClientInputWritable } from '#lib/generated/admin/types.gen.js'
import type { ConnectClientApplyPlan } from '#lib/connect-client-apply.js'
import type { ConnectClientApplyRequest, OmpOptions } from '#lib/connect.js'

export const connectClients = {
  /** Discover eligible routes and search availability without invoking paid tools. */
  ompOptions: async (apiKey: string, signal?: AbortSignal): Promise<OmpOptions> =>
    snapshot.options(snapshot.unwrap((await connectClientsOmpOptions({ ...adminSdk, signal, body: { apiKey } })).data)),
  preview: async (input: ConnectClientApplyRequest, signal?: AbortSignal): Promise<ConnectClientApplyPlan> =>
    snapshot.plan(
      snapshot.unwrap((await connectClientsPreview({ ...adminSdk, signal, body: input as ClientInputWritable })).data),
    ),
  /** Issue a temporary setup link after confirmation. Reject aborted, failed or off-origin responses. */
  createPrompt: async (projectId: string, keyId: string, input: ConnectClientApplyRequest, signal: AbortSignal) => {
    const { url } = snapshot.unwrap(
      (
        await connectClientsPrompts({
          ...adminSdk,
          body: { projectId, keyId, input: input as ClientInputWritable },
          signal,
        })
      ).data,
    )
    signal.throwIfAborted()
    const link = new URL(url)
    if (
      !['https:', 'http:'].includes(link.protocol) ||
      link.origin !== new URL(input.host).origin ||
      link.username ||
      link.password
    ) {
      throw new Error('Invalid connection prompt URL')
    }
    return link.href
  },
}
