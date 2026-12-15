/** 选项顺序也是键盘浏览顺序；首项是缺失或非法偏好使用的默认值。 */
export const palettes = ['steel', 'sky', 'teal', 'emerald', 'amber', 'coral', 'rose', 'iris'] as const
export const backgrounds = ['none', 'winter'] as const

/** 本机界面配色，与明暗模式无关。 */
export type Palette = (typeof palettes)[number]
/** 本机工作区背景，不替换原生窗口材质。 */
export type Background = (typeof backgrounds)[number]

/** 仅接收本机保存的完整配色标识，未知值回到钢蓝。 */
export function parsePalette(value: string | null | undefined): Palette {
  return palettes.find((item) => item === value) ?? palettes[0]
}

/** 仅接收内置背景标识，不把外部地址或 CSS 片段传入界面。 */
export function parseBackground(value: string | null | undefined): Background {
  return backgrounds.find((item) => item === value) ?? backgrounds[0]
}
