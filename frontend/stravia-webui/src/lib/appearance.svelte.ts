import { backgrounds, palettes, parseBackground, parsePalette, type Background, type Palette } from './appearance.js'

const paletteKey = 'stravia-palette'
const backgroundKey = 'stravia-background'

function save(key: string, value: string): void {
  try {
    localStorage.setItem(key, value)
  } catch {
    // 隐私设置或配额阻止持久化时，保留当前窗口的选择。
  }
}

class Appearance {
  #palette = $state<Palette>(palettes[0])
  #background = $state<Background>(backgrounds[0])

  get palette(): Palette {
    return this.#palette
  }

  get background(): Background {
    return this.#background
  }

  /** 在根布局接管 app.html 已恢复的首屏选择，不覆写本机存储。 */
  restore(): void {
    const { palette, background } = document.documentElement.dataset
    this.#palette = parsePalette(palette)
    this.#background = parseBackground(background)
  }

  /** 立即应用用户配色；跨窗口同步时不回写。 */
  setPalette(value: Palette, persist = true): void {
    this.#palette = value
    document.documentElement.dataset.palette = value
    if (persist) save(paletteKey, value)
  }

  /** 立即应用工作区背景；跨窗口同步时不回写。 */
  setBackground(value: Background, persist = true): void {
    this.#background = value
    document.documentElement.dataset.background = value
    if (persist) save(backgroundKey, value)
  }

  /** 同源窗口修改、删除或清空本机偏好时同步，忽略会话存储。 */
  sync(event: StorageEvent): void {
    if (event.storageArea !== localStorage) return
    if (event.key === null || event.key === paletteKey) this.setPalette(parsePalette(event.newValue), false)
    if (event.key === null || event.key === backgroundKey) this.setBackground(parseBackground(event.newValue), false)
  }
}

/** 仅在浏览器根布局初始化的当前窗口外观。 */
export const appearance = new Appearance()
