import { expect, type Locator, type Page } from '@playwright/test'

/** Run through each dismiss path while the same edit is still live. */
export async function exerciseRuleDismissal(page: Page, trigger: Locator) {
  const editor = page.getByRole('dialog', { name: 'Edit custom rule' })
  const name = editor.getByLabel('Rule name')
  const confirm = page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })
  const cancel = editor.getByRole('button', { name: 'Cancel' })
  await trigger.click()
  await expect(name).toBeFocused()
  await editor.getByRole('button', { name: 'Show secret' }).click()
  await cancel.click()
  await expect(editor).toBeHidden()
  await trigger.click()
  await expect(editor.getByRole('button', { name: 'Show secret' })).toHaveAttribute('aria-pressed', 'false')
  await name.fill('Not saved')
  for (const dismiss of [
    () => cancel.click(),
    () => editor.getByRole('button', { name: 'Close', exact: true }).click(),
    () => page.mouse.click(8, 400),
    () => page.keyboard.press('Escape'),
  ]) {
    await dismiss()
    await expect(confirm).toBeVisible()
    await confirm.getByRole('button', { name: 'Keep editing' }).click()
    await expect(confirm).toBeHidden()
    await expect(name).toHaveValue('Not saved')
    await expect(editor.locator(':focus')).toBeVisible()
  }
  await cancel.click()
  await confirm.getByRole('button', { name: 'Discard changes' }).click()
  await expect(editor).toBeHidden()
  await trigger.click()
  await expect(name).toHaveValue('Internal token')
  await page.keyboard.press('Escape')
  await expect(editor).toBeHidden()
}

/** Deliberately fail validation twice before allowing a single scoped update through. */
export async function exerciseRuleSave(page: Page, trigger: Locator, endpoint: string) {
  const editor = page.getByRole('dialog', { name: 'Edit custom rule' })
  const save = editor.getByRole('button', { name: 'Save rule' })
  const gate = Promise.withResolvers<void>()
  const writes: unknown[] = []
  await page.route(`**${endpoint}`, async (route) => {
    const request = route.request()
    expect(request.method()).toBe('PUT')
    writes.push(request.postDataJSON())
    if (writes.length <= 2) {
      const params =
        writes.length === 1
          ? { field: 'description', reason: 'too_long' }
          : { field: 'min_entropy', reason: 'out_of_range' }
      return route.fulfill({ status: 422, json: { error: 'invalid', code: 'custom_credential_rule_invalid', params } })
    }
    await gate.promise
    return route.fallback()
  })
  await trigger.click()
  const enabled = editor.getByRole('switch', { name: 'Enable this rule' })
  await expect(enabled).toHaveAccessibleDescription(/are no longer replaced/)
  await enabled.click()
  const note = editor.getByLabel('Note', { exact: true })
  await note.fill('x'.repeat(1025))
  await save.click()
  await expect(note).toHaveAttribute('aria-invalid', 'true')
  await expect(note).toHaveAccessibleDescription('This value is too long.')
  await note.fill('Correction')
  await editor.getByLabel('Text to protect').fill('temporary secret')
  const pattern = editor.getByRole('tab', { name: 'Rule', exact: true })
  await pattern.click()
  const expression = editor.getByLabel('Matching expression')
  await expression.fill('internal-(.+)')
  await editor.getByRole('tab', { name: 'Simple' }).click()
  await expect(editor.getByLabel('Text to protect')).toHaveValue('temporary secret')
  await pattern.click()
  await expect(expression).toHaveValue('internal-(.+)')
  const advanced = editor.getByRole('button', { name: 'Advanced' })
  await advanced.click()
  const entropy = editor.getByLabel('Minimum randomness (entropy)')
  await entropy.fill('9')
  await advanced.click()
  await save.click()
  await expect(entropy).toBeVisible()
  await expect(entropy).toHaveAccessibleDescription('Enter a number from 0 to 8.')
  await expect(entropy).toBeFocused()
  await entropy.fill('3.5')
  try {
    await save.click()
    await expect(save).toHaveAttribute('aria-busy', 'true')
    await expect(save).toBeDisabled()
    await expect(enabled).toBeDisabled()
    await expect(entropy).toBeDisabled()
    await expect(editor.getByRole('button', { name: 'Cancel' })).toBeDisabled()
    await page.keyboard.press('Enter')
    await page.keyboard.press('Escape')
    await expect(editor).toBeVisible()
    await expect(page.getByRole('alertdialog')).toHaveCount(0)
  } finally {
    gate.resolve()
  }
  await expect(editor).toBeHidden()
  expect(writes).toHaveLength(3)
  expect(writes[2]).toEqual({
    name: 'Internal token',
    description: 'Correction',
    enabled: false,
    spec: { mode: 'pattern', regex: 'internal-(.+)', secret_group: 0, keywords: [], min_entropy: 3.5 },
  })
  await trigger.click()
  if (endpoint.startsWith('/api/v1/reversible-redaction/')) {
    await expect(expression).toHaveValue('')
    await advanced.click()
    await expect(entropy).toHaveValue('')
  } else {
    await expect(expression).toHaveValue('internal-(.+)')
    await expect(entropy).toHaveValue('3.5')
  }
  await expect(enabled).not.toBeChecked()
}
