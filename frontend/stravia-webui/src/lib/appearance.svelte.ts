import { resolveSurface, type Surface } from '@dawnroof/ui/utils/appearance'
import { resolvePalette, palettes, parseBackground, parsePalette, type Background, type Palette } from './appearance.js'
import type { CustomBackground } from './custom-background-store.js'
import { numberScale, parseNumberScale, type NumberScale } from './number-scale.js'

const surfaceKey = 'stravia-surface'
const paletteKey = 'stravia-palette'
const backgroundKey = 'stravia-background'
const numberScaleKey = 'stravia-number-scale'

type LoadedBackground = CustomBackground & { url: string; localOnly: boolean }

/** 首屏缓存和同源窗口通知不作为账号写入成功的依据。 */
export function cachePreference(key: string, value: string): void {
  try {
    localStorage.setItem(key, value)
  } catch {
    // 隐私设置或配额阻止本机缓存时，仍可从账号恢复。
  }
}

class Appearance {
  #ink = $state(false)
  #surface = $state<Surface>('slate')
  #palette = $state<Palette>(palettes[0])
  #background = $state<Background>('none')
  #customBackground = $state.raw<LoadedBackground | null>()

  get accent() {
    return this.#ink ? 'ink' : resolvePalette(this.#palette)
  }

  get surface() {
    return this.#surface
  }

  setSurface(surface: Surface, persist = true): void {
    this.#surface = surface
    document.documentElement.dataset.surface = surface
    if (persist) cachePreference(surfaceKey, surface)
  }

  setInk(enabled: boolean, persist = true): void {
    this.#ink = enabled
    document.documentElement.dataset.palette = this.accent
    if (persist) cachePreference(paletteKey, this.accent)
  }

  get palette(): Palette {
    return this.#palette
  }

  get background(): Background {
    return this.#background
  }

  /** 账号的单张自定义背景。首次读取完成前为 undefined，空位为 null。 */
  get customBackground(): LoadedBackground | null | undefined {
    return this.#customBackground
  }

  #applyScene(): void {
    const root = document.documentElement
    const selected = this.#background === 'custom' && this.#customBackground
    if (selected) {
      root.style.setProperty('--custom-scene', `url("${selected.url}")`)
      root.style.setProperty('--custom-position', String(selected.position / 100))
      root.style.setProperty('--custom-highlight', `${selected.highlight}%`)
      root.dataset.background = 'custom'
    } else {
      root.style.removeProperty('--custom-scene')
      root.style.removeProperty('--custom-position')
      root.style.removeProperty('--custom-highlight')
      root.dataset.background = this.#background === 'winter' ? 'winter' : 'none'
    }
  }

  /** 图像仅在确认账号归属后传入；释放已经不再展示的对象 URL。 */
  applyRecord(item: CustomBackground | null, localOnly = false): void {
    const previous = this.#customBackground
    if (!item) {
      this.#customBackground = null
    } else if (item.revision !== previous?.revision || localOnly !== previous.localOnly) {
      const url = previous?.blob === item.blob ? previous.url : URL.createObjectURL(item.blob)
      this.#customBackground = { ...item, url, localOnly }
    }
    this.#applyScene()
    if (previous && previous.url !== this.#customBackground?.url) URL.revokeObjectURL(previous.url)
  }

  /** 接管 app.html 恢复的首屏配色与背景标识，未鉴权时不读图片。 */
  restore(): void {
    const { palette, background, surface } = document.documentElement.dataset
    this.#ink = palette === 'ink'
    this.#surface = resolveSurface(surface)
    this.#palette = parsePalette(palette)
    this.#background = parseBackground(background)
    this.setNumberScale(parseNumberScale(localStorage.getItem(numberScaleKey)), false)
  }

  /** 只改变本窗口的用量展示；本机缓存也用于通知同源窗口。 */
  setNumberScale(value: NumberScale, persist = true): void {
    numberScale.current = value
    if (persist) cachePreference(numberScaleKey, value)
  }

  setPalette(value: Palette, persist = true): void {
    this.#palette = value
    if (!this.#ink) this.setInk(false, persist)
  }

  setBackground(value: Background, persist = true): void {
    this.#background = value === 'custom' && !this.#customBackground ? 'none' : value
    this.#applyScene()
    if (persist) cachePreference(backgroundKey, this.#background)
  }

  /** 同源窗口修改首屏缓存时只更新显示，不再次提交。 */
  sync(event: StorageEvent): void {
    if (event.key === null || event.key === surfaceKey) this.setSurface(resolveSurface(event.newValue), false)
    if (event.key === null || event.key === paletteKey) {
      if (event.newValue !== 'ink') this.#palette = parsePalette(event.newValue)
      this.setInk(event.newValue === 'ink', false)
    }
    if (event.key === null || event.key === backgroundKey) this.setBackground(parseBackground(event.newValue), false)
    if (event.key === null || event.key === numberScaleKey) this.setNumberScale(parseNumberScale(event.newValue), false)
  }
}

/** 仅在浏览器根布局初始化的当前窗口外观。 */
export const appearance = new Appearance()
