import type { Locator } from '@playwright/test'

/** 单层范围弹窗：先选日期（会自动转到结束端），再激活目标端编辑时钟。 */
export async function setEndpoint(dialog: Locator, side: 'Start' | 'End', value: string) {
  const [date, time] = value.split('T')
  const endpoint = dialog.getByRole('button', { name: new RegExp(`^${side}( time)?\\s*\\d`) })
  await endpoint.click()
  const monthIndex = (date: string) => Number(date.slice(0, 4)) * 12 + Number(date.slice(5, 7))
  const current = await dialog.locator('[data-date]:not([data-outside-month])').first().getAttribute('data-date')
  if (!current) throw new Error('Missing calendar month')
  const delta = monthIndex(date) - monthIndex(current)
  const arrow = dialog.locator(delta < 0 ? '[data-calendar-prev-button]' : '[data-calendar-next-button]')
  for (let i = 0; i < Math.abs(delta); i++) await arrow.click()
  await dialog.locator(`[data-date="${date}"]:not([data-outside-month])`).click()
  await endpoint.click()
  const parts = time.split(':')
  const inputs = dialog.getByRole('spinbutton')
  for (let i = 0; i < (await inputs.count()); i++) await inputs.nth(i).fill(parts[i] ?? '00')
}
