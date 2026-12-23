import { adminSdk } from './admin-sdk.js'
import { accountData, accountReceipt, present, requireAccountResult } from './account-response.js'
import { accountPreferencesGet, accountPreferencesUpdate, accountBackgroundGet } from './generated/admin/index.js'
import {
  builtinBackgrounds,
  palettes,
  CUSTOM_BACKGROUND_MAX_BYTES,
  isWithinSourceDimensionBudget,
  readImageDimensions,
  validateCustomBackgroundFile,
  type Background,
  type Palette,
} from './appearance.js'
import type { CustomBackground } from './custom-background-store.js'
import type { Locale } from './localization.svelte.js'
import type { NumberScale } from './number-scale.js'

/** 账号保存的是用户选择，不是当前系统实际解析出的明暗模式。 */
export interface PreferenceValues {
  theme: 'system' | 'light' | 'dark'
  palette: Palette
  background: Background
  locale: Locale
  number_scale: NumberScale
  experimental: boolean
}

type Metadata = Omit<CustomBackground, 'blob'>
type EncodedImage = { mime: string; data: string }
/** 当前账号的轻量快照；null 表示该项还未设置，图片按版本单独读取。 */
export type Preferences = { [K in keyof PreferenceValues]: PreferenceValues[K] | null } & {
  owner: string
  custom: Metadata | null
}

/** 只读取当前会话所属账号的偏好摘要，未设置的项为 null。 */
export async function readPreferences(): Promise<Preferences> {
  const snapshot = accountData((await accountPreferencesGet(adminSdk)).data)
  requireAccountResult(
    snapshot &&
      present(snapshot.owner) &&
      [null, 'system', 'dark', 'light'].includes(snapshot.theme) &&
      (snapshot.palette === null || palettes.includes(snapshot.palette)) &&
      [null, 'en-US', 'zh-CN'].includes(snapshot.locale) &&
      [null, 'chinese', 'international'].includes(snapshot.number_scale) &&
      [null, ...builtinBackgrounds, 'custom'].includes(snapshot.background) &&
      (snapshot.background !== 'custom' || !!snapshot.custom) &&
      (snapshot.experimental === null || typeof snapshot.experimental === 'boolean'),
  )
  const custom = snapshot.custom
  requireAccountResult(
    custom === null ||
      (custom &&
        present(custom.revision) &&
        typeof custom.name === 'string' &&
        Number.isInteger(custom.position) &&
        Math.abs(custom.position) <= 100 &&
        Number.isInteger(custom.highlight) &&
        custom.highlight >= 0 &&
        custom.highlight <= 100),
  )
  return snapshot
}

/** 下载同一账号、同一版本的受限光栅图，拒绝读取期间发生的账号或图片切换。 */
export async function readAccountBackground(owner: string, metadata: Metadata): Promise<CustomBackground> {
  const image = accountData((await accountBackgroundGet(adminSdk)).data)
  requireAccountResult(image && present(image.data) && present(image.mime))
  if (!image || image.owner !== owner || image.revision !== metadata.revision) {
    throw new Error('Background changed while loading')
  }
  if (image.data.length > 4 * Math.ceil(CUSTOM_BACKGROUND_MAX_BYTES / 3)) throw new Error('Background too large')
  const binary = atob(image.data)
  if (validateCustomBackgroundFile({ type: image.mime, size: binary.length })) throw new Error('Invalid background')
  const bytes = new Uint8Array(binary.length)
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i)
  const dimensions = readImageDimensions(bytes, image.mime)
  if (!dimensions || !isWithinSourceDimensionBudget(dimensions.width, dimensions.height)) {
    throw new Error('Invalid background dimensions')
  }
  return { ...metadata, blob: new Blob([bytes], { type: image.mime }) }
}

function encodeImage(blob: Blob): Promise<EncodedImage> {
  if (validateCustomBackgroundFile(blob)) throw new Error('Invalid background')
  const { promise, resolve, reject } = Promise.withResolvers<EncodedImage>()
  const reader = new FileReader()
  reader.onload = () => {
    const url = reader.result as string
    resolve({ mime: blob.type, data: url.slice(url.indexOf(',') + 1) })
  }
  reader.onerror = () => reject(reader.error)
  reader.readAsDataURL(blob)
  return promise
}

type ImageChange = { previous: string | null; next: CustomBackground | null; upload: boolean }

/** 按交互顺序提交增量。只在首次保存或更换时发送图像，冲突和写入失败由调用方显示。 */
export class AccountPreferences {
  readonly owner: string
  #pending: Promise<void> = Promise.resolve()

  constructor(owner: string) {
    this.owner = owner
  }

  save(values: Partial<PreferenceValues>, change?: ImageChange): Promise<void> {
    const saving = this.#pending.then(async () => {
      let custom
      if (change) {
        let value = null
        if (change.next) {
          const { revision, name, position, highlight, blob } = change.next
          const image = change.upload ? await encodeImage(blob) : undefined
          value = { revision, name, position, highlight, image }
        }
        custom = { previous: change.previous, value }
      }
      const receipt = accountReceipt(
        (await accountPreferencesUpdate({ ...adminSdk, body: { owner: this.owner, ...values, custom } })).data,
      )
      requireAccountResult(receipt.ok === true && !('data' in receipt))
    })
    // 返回原始拒绝给发起者，不能让一次失败阻止用户之后的操作。
    this.#pending = saving.catch(() => undefined)
    return saving
  }
}
