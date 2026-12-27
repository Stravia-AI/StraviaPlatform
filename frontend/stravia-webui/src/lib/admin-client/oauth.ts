import { adminSdk } from '#lib/admin-sdk.js'
import {
  oauthInit,
  oauthRefreshToken,
  oauthStatus,
  oauthCancel,
  oauthComplete,
  oauthProxy,
} from '#lib/generated/admin/index.js'
import type { Locale } from '#lib/paraglide/runtime.js'
import type {
  OAuthCallbackMode,
  OAuthCandidateConfiguration,
  OAuthSessionInitData,
  OAuthSessionReadyData,
  OAuthSessionStatusData,
} from '#lib/types.js'

export const oauth = {
  init: async (
    vendorId: string,
    channel: string,
    configuration: OAuthCandidateConfiguration,
    proxyMode: string,
    callbackMode: OAuthCallbackMode,
    locale: Locale,
  ) =>
    (
      await oauthInit({
        ...adminSdk,
        body: {
          vendor_id: vendorId,
          channel,
          proxy_mode: proxyMode,
          callback_mode: callbackMode,
          locale,
          ...configuration,
        },
      })
    ).data.data as OAuthSessionInitData,
  authenticateRefreshToken: async (
    vendorId: string,
    channel: string,
    configuration: OAuthCandidateConfiguration,
    proxyMode: string,
    refreshToken: string,
  ) =>
    (
      await oauthRefreshToken({
        ...adminSdk,
        body: { vendor_id: vendorId, channel, proxy_mode: proxyMode, ...configuration, refresh_token: refreshToken },
      })
    ).data.data as OAuthSessionReadyData,
  status: async (session_id: string, signal?: AbortSignal) =>
    (await oauthStatus({ ...adminSdk, path: { session_id }, signal })).data.data as OAuthSessionStatusData,
  cancel: async (session_id: string) => {
    await oauthCancel({ ...adminSdk, path: { session_id } })
  },
  updateProxy: async (session_id: string, proxy_mode: string) =>
    (await oauthProxy({ ...adminSdk, path: { session_id }, body: { proxy_mode } })).data.data as OAuthSessionStatusData,
  complete: async (session_id: string, type: 'callback_url' | 'manual', value: string) => {
    await oauthComplete({ ...adminSdk, path: { session_id }, body: { input: { type, value } } })
  },
}
