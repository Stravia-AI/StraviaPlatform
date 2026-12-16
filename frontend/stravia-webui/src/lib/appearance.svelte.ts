import { backgrounds, palettes, parseBackground, parsePalette, type Background, type Palette } from './appearance.js'
import {
  deleteCustomBackground,
  encodeCustomBackground,
  loadCustomBackground,
  saveCustomBackground,
} from './custom-background-store.js'

const paletteKey = 'stravia-palette'
const backgroundKey = 'stravia-background'
const customBackgroundRevKey = 'stravia-custom-background-rev'
const customSceneProperty = '--custom-scene'

function save(key: string, value: string): void {
  try {
    localStorage.setItem(key, value)
  } catch {
    // 隐私设置或配额阻止持久化时，保留当前窗口的选择。
  }
}

function removeKey(key: string): void {
  try {
    localStorage.removeItem(key)
  } catch {
    // 隐私设置阻止清理时忽略。
  }
}

function nextRevision(): string {
  return typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
    ? crypto.randomUUID()
    : `${Date.now()}-${Math.random().toString(36).slice(2)}`
}

class Appearance {
  #palette = $state<Palette>(palettes[0])
  #background = $state<Background>(backgrounds[0])
  #customBackgroundUrl = $state<string | null>(null)
  #customLoadGeneration = 0
  #backgroundSelectionGeneration = 0

  get palette(): Palette {
    return this.#palette
  }

  get background(): Background {
    return this.#background
  }

  /** 当前已加载的本机自定义背景 Object URL，未上传或已移除时为 `null`。 */
  get customBackgroundUrl(): string | null {
    return this.#customBackgroundUrl
  }

  get hasCustomBackground(): boolean {
    return this.#customBackgroundUrl !== null
  }

  #applyCustomBlob(blob: Blob | null): void {
    const previous = this.#customBackgroundUrl
    if (blob) {
      const nextUrl = URL.createObjectURL(blob)
      this.#customBackgroundUrl = nextUrl
      document.documentElement.style.setProperty(customSceneProperty, `url("${nextUrl}")`)
    } else {
      this.#customBackgroundUrl = null
      document.documentElement.style.removeProperty(customSceneProperty)
    }
    if (previous) URL.revokeObjectURL(previous)
  }

  async #reloadCustomBackground(): Promise<void> {
    const generation = ++this.#customLoadGeneration
    try {
      const blob = await loadCustomBackground()
      if (generation !== this.#customLoadGeneration) return
      this.#applyCustomBlob(blob)
      if (!blob && this.#background === 'custom') {
        this.setBackground('none', false)
      }
    } catch {
      if (generation !== this.#customLoadGeneration) return
      this.#applyCustomBlob(null)
      if (this.#background === 'custom') {
        this.setBackground('none', false)
      }
    }
  }

  /** 在根布局接管 app.html 已恢复的首屏选择，不覆写本机存储。 */
  restore(): void {
    const { palette, background } = document.documentElement.dataset
    this.#palette = parsePalette(palette)
    this.#background = parseBackground(background)
    void this.#reloadCustomBackground()
  }

  /** 立即应用用户配色；跨窗口同步时不回写。 */
  setPalette(value: Palette, persist = true): void {
    this.#palette = value
    document.documentElement.dataset.palette = value
    if (persist) save(paletteKey, value)
  }

  /** 立即应用工作区背景；跨窗口同步时不回写。 */
  setBackground(value: Background, persist = true): void {
    if (value === 'custom' && persist && !this.hasCustomBackground) return
    this.#backgroundSelectionGeneration += 1
    this.#background = value
    document.documentElement.dataset.background = value
    if (persist) save(backgroundKey, value)
  }

  /**
   * 校验、重编码并持久化本机自定义背景，成功后在用户未切换其他背景的前提下启用为当前背景并通知同源窗口。
   * 失败时保留既有背景与存储，不切换当前选择。
   */
  async uploadCustomBackground(file: File): Promise<void> {
    const selectionGeneration = this.#backgroundSelectionGeneration
    const encoded = await encodeCustomBackground(file)
    await saveCustomBackground(encoded)
    this.#customLoadGeneration += 1
    this.#applyCustomBlob(encoded)
    if (this.#backgroundSelectionGeneration === selectionGeneration) {
      this.#backgroundSelectionGeneration += 1
      this.#background = 'custom'
      document.documentElement.dataset.background = 'custom'
      save(backgroundKey, 'custom')
    }
    save(customBackgroundRevKey, nextRevision())
  }

  /** 删除本机自定义背景；若当前正在使用自定义背景则回退到「无」。 */
  async removeCustomBackground(): Promise<void> {
    await deleteCustomBackground()
    this.#customLoadGeneration += 1
    this.#applyCustomBlob(null)
    removeKey(customBackgroundRevKey)
    if (this.#background === 'custom') {
      this.setBackground('none')
    }
  }

  /** 同源窗口修改、删除或清空本机偏好时同步，忽略会话存储。 */
  sync(event: StorageEvent): void {
    if (event.storageArea !== localStorage) return
    if (event.key === null || event.key === paletteKey) this.setPalette(parsePalette(event.newValue), false)
    if (event.key === null || event.key === backgroundKey) {
      const next = parseBackground(event.newValue)
      this.setBackground(next, false)
      if (next === 'custom' && !this.hasCustomBackground) {
        void this.#reloadCustomBackground()
      }
    }
    if (event.key === null || event.key === customBackgroundRevKey) {
      void this.#reloadCustomBackground()
    }
  }
}

/** 仅在浏览器根布局初始化的当前窗口外观。 */
export const appearance = new Appearance()
