import { setMode, userPrefersMode } from 'mode-watcher'
import { SvelteSet } from 'svelte/reactivity'
import { toast } from 'svelte-sonner'
import {
  AccountPreferences,
  readAccountBackground,
  readPreferences,
  type Preferences,
  type PreferenceValues,
} from './account-preferences.js'
import { parseBackground, parsePalette } from './appearance.js'
import { appearance, cachePreference } from './appearance.svelte.js'
import {
  backgroundRevision,
  cacheCustomBackground,
  CustomBackgroundError,
  customBackgroundRevKey,
  encodeCustomBackground,
  loadCustomBackground,
  type CustomBackground,
} from './custom-background-store.js'
import { experimentalFeatures } from './experimental-features.svelte.js'
import { localeState } from './localization.svelte.js'
import { numberScale, parseNumberScale } from './number-scale.js'
import * as m from './paraglide/messages.js'

const ownerKey = 'stravia-preference-owner'
type Field = keyof PreferenceValues

function currentValues(): PreferenceValues {
  return {
    theme: userPrefersMode.current ?? 'system',
    palette: appearance.palette,
    background: appearance.background,
    locale: localeState.current,
    number_scale: numberScale.current,
    experimental: experimentalFeatures.enabled,
  }
}

function apply(values: Partial<PreferenceValues>): void {
  if (values.theme && values.theme !== userPrefersMode.current) setMode(values.theme)
  if (values.palette && values.palette !== appearance.palette) appearance.setPalette(values.palette)
  if (values.background && values.background !== appearance.background) appearance.setBackground(values.background)
  if (values.locale && values.locale !== localeState.current) localeState.set(values.locale)
  if (values.number_scale && values.number_scale !== numberScale.current) appearance.setNumberScale(values.number_scale)
  if (values.experimental !== undefined && values.experimental !== experimentalFeatures.enabled) {
    experimentalFeatures.setEnabled(values.experimental)
  }
}

async function cacheImage(owner: string, item: CustomBackground | null): Promise<void> {
  try {
    await cacheCustomBackground(owner, item)
  } catch {
    // 账号已提交，缓存失败不能让用户重复上传或把已删除的图放回来。
    console.warn('Failed to cache account background')
  }
}

class PersonalSettings {
  #account?: AccountPreferences
  #saved?: PreferenceValues
  #generation = 0
  #latest = new Map<Field, number>()
  #pending = 0
  #refreshing?: number
  #refreshAfterWrite = false
  #selection = 0
  #imageGeneration = 0
  #syncError = $state(false)
  readonly verifying = new SvelteSet<Field>()
  #verify(key: Field) {
    this.verifying.add(key)
    this.#syncError = true
    this.#refreshAfterWrite = true
  }

  get syncError(): boolean {
    return this.#syncError
  }

  /** 只在登录后调用。切换账号时不继承上一账号的本机缓存或实验开关。 */
  async refresh(): Promise<void> {
    if (this.#pending) {
      this.#refreshAfterWrite = true
      return
    }
    const generation = this.#generation
    // 写入使前一次读取失效，重连等新的同步请求无需等待旧读取返回。
    if (this.#refreshing === generation) return
    this.#refreshing = generation
    try {
      const snapshot = await readPreferences()
      if (generation !== this.#generation) return
      const { owner, custom } = snapshot
      if (this.#account && owner !== this.#account.owner) {
        // 另一个窗口切换了登录账号，应用里还有其他属于原账号的查询和编辑草稿。
        window.location.reload()
        return
      }
      const initial = !this.#account
      const previousOwner = localStorage.getItem(ownerKey)
      const changed = initial && previousOwner !== null && previousOwner !== owner
      if (changed) appearance.setInk(false)
      const current = currentValues()
      const values: PreferenceValues = {
        theme: snapshot.theme ?? (changed ? 'system' : current.theme),
        palette: parsePalette(snapshot.palette ?? (changed ? null : current.palette)),
        background: parseBackground(snapshot.background ?? (changed ? null : current.background)),
        locale: snapshot.locale ?? (changed ? 'en-US' : current.locale),
        number_scale: parseNumberScale(snapshot.number_scale),
        experimental: snapshot.experimental ?? (!changed && current.experimental),
      }
      if (initial) {
        this.#account = new AccountPreferences(owner)
        cachePreference(ownerKey, owner)
      }
      for (const key of this.verifying) if (key !== 'background') this.verifying.delete(key)
      this.#saved = values
      this.#syncError = false
      // 图片可能很大，或单独加载失败，不能阻塞登录、语言和其他偏好。
      apply({ ...values, background: values.background === 'custom' ? undefined : values.background })
      const resumedBackground = initial && !changed && this.#resumePending(owner, current, !!custom)
      void this.#restoreImage(snapshot, resumedBackground ? current.background : values.background)
    } catch {
      if (generation === this.#generation) {
        this.#syncError = true
      }
    } finally {
      if (this.#refreshing === generation) this.#refreshing = undefined
    }
  }

  async #restoreImage({ owner, custom }: Preferences, background: PreferenceValues['background']): Promise<void> {
    const displayed = appearance.customBackground
    const generation = ++this.#imageGeneration
    const selection = this.#selection
    try {
      // 旧图可能刚在其他窗口被移除，不能只比较服务端的空版本。
      const verify = this.verifying.has('background')
      if (verify || displayed === undefined || displayed?.localOnly || displayed?.revision !== custom?.revision) {
        const cached = await loadCustomBackground(owner).catch(() => {
          console.warn('Failed to read background cache')
          return null
        })
        if (generation !== this.#imageGeneration) return
        const localOnly = !custom && !!cached?.localOnly
        let item = localOnly ? cached.item : null
        if (custom) {
          item =
            !verify && cached?.item.revision === custom.revision && !cached.localOnly
              ? { ...custom, blob: cached.item.blob }
              : await readAccountBackground(owner, custom)
        }
        if (generation !== this.#imageGeneration) return
        appearance.applyRecord(item, localOnly)
        if (item?.revision !== cached?.item.revision) void cacheImage(owner, item)
      }
      if (selection === this.#selection && background === 'custom') {
        appearance.setBackground(appearance.customBackground ? 'custom' : 'none')
      }
      this.verifying.delete('background')
    } catch {
      if (generation !== this.#imageGeneration) return
      this.#syncError = true
    }
  }

  // 只记录当前标签页仍未确认的选择。刷新时从首屏缓存重取已校验的值，绝不重放图片上传。
  #resumePending(owner: string, current: PreferenceValues, hasImage: boolean): boolean {
    let background = false
    try {
      for (const key of Object.keys(current) as Field[]) {
        const pendingKey = `stravia-pending:${owner}:${key}`
        if (!sessionStorage.getItem(pendingKey)) continue
        if (key === 'background') {
          if (current.background === 'custom' && !hasImage) {
            sessionStorage.removeItem(pendingKey)
            continue
          }
          background = true
        }
        this.change(key, current[key])
      }
    } catch (error) {
      console.warn('Cannot restore pending preference', error)
    }
    return background
  }

  #finishWrite(account: AccountPreferences): void {
    if (account !== this.#account) return
    this.#pending--
    if (!this.#pending && this.#refreshAfterWrite) {
      this.#refreshAfterWrite = false
      void this.refresh()
    }
  }

  /** 本窗口即时预览。只回滚失败且未被该字段后续选择替代的操作。 */
  change<K extends Field>(key: K, value: PreferenceValues[K]): void {
    const account = this.#account
    const saved = this.#saved
    if (!account || !saved || this.verifying.has(key)) {
      toast.error(m.account_preferences_save_failed())
      return
    }
    if (key === 'background') this.#selection++
    const patch = { [key]: value }
    const generation = ++this.#generation
    this.#latest.set(key, generation)
    this.#pending++
    apply(patch)
    const pendingKey = `stravia-pending:${account.owner}:${key}`
    try {
      sessionStorage.setItem(pendingKey, '1')
    } catch (error) {
      console.warn('Cannot cache pending preference', error)
    }
    void account
      .save(patch)
      .then(
        () => {
          saved[key] = value
        },
        () => {
          if (this.#latest.get(key) !== generation) return
          this.#verify(key)
          apply({ [key]: saved[key] })
          toast.error(m.account_preferences_save_failed())
        },
      )
      .finally(() => {
        if (this.#latest.get(key) === generation) {
          this.#latest.delete(key)
          try {
            sessionStorage.removeItem(pendingKey)
          } catch (error) {
            console.warn('Cannot clear pending preference', error)
          }
        }
        this.#finishWrite(account)
      })
  }

  async #commit(previous: string | undefined, next: CustomBackground | null, select = false): Promise<void> {
    const account = this.#account
    const old = appearance.customBackground
    if (!account || !this.#saved || this.verifying.has('background') || old?.revision !== previous) {
      throw new CustomBackgroundError('storage_failed', 'Background changed')
    }
    const selection = this.#selection
    this.#generation++
    this.#imageGeneration++
    this.#pending++
    try {
      if (!next && old?.localOnly) {
        await cacheCustomBackground(account.owner, null)
      } else {
        await account.save(select ? { background: 'custom' } : {}, {
          previous: old?.localOnly ? null : (previous ?? null),
          next,
          upload: !!old?.localOnly || old?.blob !== next?.blob,
        })
      }
      if (account !== this.#account) return
      // 先发布已确认的回滚基线。写入本机缓存期间用户可能已切换到另一个背景。
      if (select) this.#saved.background = 'custom'
      else if (!next && this.#saved.background === 'custom') this.#saved.background = 'none'
      appearance.applyRecord(next)
      if (select && selection === this.#selection) appearance.setBackground('custom')
      else if (!next && appearance.background === 'custom') appearance.setBackground('none')
      if (next || !old?.localOnly) await cacheImage(account.owner, next)
      if (account !== this.#account) return
      cachePreference(customBackgroundRevKey, next?.revision ?? backgroundRevision())
    } catch (error) {
      if (account === this.#account) this.#verify('background')
      throw new CustomBackgroundError('storage_failed', 'Could not save account background', error)
    } finally {
      this.#finishWrite(account)
    }
  }

  /** 首次上传时一并选中新图，编码期间的手动切换优先。 */
  async uploadCustomBackground(file: File): Promise<void> {
    const account = this.#account
    const selection = this.#selection
    const blob = await encodeCustomBackground(file)
    if (account !== this.#account) throw new CustomBackgroundError('storage_failed', 'Account changed')
    await this.#commit(
      undefined,
      {
        revision: backgroundRevision(),
        blob,
        name: file.name.replace(/\.(png|jpe?g|webp)$/i, '').trim() || file.name,
        position: 0,
        highlight: 100,
      },
      selection === this.#selection,
    )
  }

  /** 旧图只有在用户主动保存时才上传。 */
  async updateCustomBackground(item: CustomBackground): Promise<void> {
    const { revision, name, position, highlight, blob } = item
    await this.#commit(
      revision,
      { revision: backgroundRevision(), name, position, highlight, blob },
      !!appearance.customBackground?.localOnly && appearance.background === 'custom',
    )
  }

  async removeCustomBackground(item: CustomBackground): Promise<void> {
    await this.#commit(item.revision, null)
  }

  /** 同源窗口通过存储通知更新。仅在返回页面或联网时检查其他设备的更改，不轮询。 */
  connect(): () => void {
    const refresh = () => {
      if (!document.hidden) void this.refresh()
    }
    const online = () => void this.refresh()
    const sync = (event: StorageEvent) => {
      if (event.storageArea !== localStorage || !this.#account) return
      if (event.key === ownerKey && event.newValue !== this.#account.owner) {
        window.location.reload()
        return
      }
      if (event.key === customBackgroundRevKey) void this.refresh()
      else if (event.key === 'stravia-locale' && (event.newValue === 'en-US' || event.newValue === 'zh-CN')) {
        localeState.set(event.newValue, false)
      } else appearance.sync(event)
    }
    window.addEventListener('storage', sync)
    window.addEventListener('focus', refresh)
    window.addEventListener('online', online)
    document.addEventListener('visibilitychange', refresh)
    return () => {
      window.removeEventListener('storage', sync)
      window.removeEventListener('focus', refresh)
      window.removeEventListener('online', online)
      document.removeEventListener('visibilitychange', refresh)
      this.#generation++
      this.#imageGeneration++
      this.#latest.clear()
      this.verifying.clear()
      this.#pending = 0
      this.#refreshing = undefined
      this.#syncError = false
      this.#account = undefined
      this.#saved = undefined
      this.#refreshAfterWrite = false
      appearance.applyRecord(null)
    }
  }
}

/** 当前管理会话的个人设置。在公开页面不拉取、不写入账号。 */
export const personalSettings = new PersonalSettings()
