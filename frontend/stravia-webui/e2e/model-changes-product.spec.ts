import { expect } from '@playwright/test'
import { test, stopProxy } from './management-fixture'
import { createServer } from 'node:http'
import { once } from 'node:events'
import type { Provider } from '../src/lib/types'

test('real backend records discovery, manual policy, failure and retained deleted-service history', async ({
  startProduct,
  page,
}) => {
  let inventory = ['first-synthetic']
  let fail = false
  const upstream = createServer((request, response) => {
    if (request.method === 'GET' && request.url?.endsWith('/models')) {
      response.writeHead(fail ? 503 : 200, { 'content-type': 'application/json' })
      response.end(
        JSON.stringify(
          fail
            ? { error: 'Synthetic discovery unavailable' }
            : {
                object: 'list',
                data: inventory.map((id) => ({ id, object: 'model', owned_by: 'synthetic', created: 1 })),
              },
        ),
      )
    } else {
      response.writeHead(404)
      response.end()
    }
  })
  upstream.listen(0, '127.0.0.1')
  await once(upstream, 'listening')
  const address = upstream.address()
  if (!address || typeof address === 'string') throw new Error('Loopback upstream has no TCP address')
  const upstreamOrigin = `http://127.0.0.1:${address.port}`
  try {
    const { origin, api } = await startProduct(`${upstreamOrigin}/catalog`)
    const provider = await api<Provider>('/providers', 'POST', {
      name: 'Browser history service',
      source: {
        type: 'custom',
        vendor: 'custom',
        channel: 'default',
        protocol: 'openai-compatible',
        base_url: upstreamOrigin,
      },
      credential: { type: 'none' },
    })
    await page.goto(`${origin}/providers/${provider.id}?view=models&sync=created`)
    const manualSync = page.getByRole('button', { name: 'Sync models', exact: true }).first()
    await expect(page).toHaveURL(`${origin}/admin/providers/${provider.id}?view=models`)
    await manualSync.click()
    await expect(page.locator('[data-sonner-toast]')).toContainText('Added 1')
    inventory = ['second-synthetic']
    await manualSync.click()
    const toast = page.locator('[data-sonner-toast]').filter({ hasText: 'Added 1 · No longer offered 1' })
    await expect(toast).toBeVisible()
    await toast.getByRole('button', { name: 'View details' }).click()
    const panel = page.getByRole('dialog', { name: 'Change history' })
    const details = panel.getByLabel('View details', { exact: true })
    await expect(details).toContainText('first-synthetic')
    await expect(details).toContainText('second-synthetic')
    await page.keyboard.press('Escape')
    const detail = await api<{ revision: number }>(`/providers/${provider.id}/model?model_id=second-synthetic`)
    await api(`/providers/${provider.id}/model/selection`, 'PATCH', {
      model_id: 'second-synthetic',
      policy: 'force_disabled',
      revision: detail.revision,
    })
    await page.getByRole('button', { name: 'Change history', exact: true }).click()
    const policyBatch = panel.getByRole('button').filter({ hasText: 'Availability policy changed' })
    await policyBatch.focus()
    await page.keyboard.press('Enter')
    await expect(panel).toContainText("Don't allow")
    await page.keyboard.press('Escape')
    await page.getByRole('switch', { name: 'Automatic sync' }).click()
    await expect(page.getByRole('switch', { name: 'Automatic sync' })).not.toBeChecked()
    fail = true
    await manualSync.click()
    await expect(page.locator('[data-sonner-toast]').filter({ hasText: 'Model sync failed' })).toBeVisible()
    await api(`/providers/${provider.id}`, 'DELETE')
    // Browse deleted-service history from the normal, nonempty list toolbar.
    await api('/providers', 'POST', {
      name: 'Remaining browser service',
      source: {
        type: 'custom',
        vendor: 'custom',
        channel: 'default',
        protocol: 'openai-compatible',
        base_url: upstreamOrigin,
      },
      credential: { type: 'none' },
    })
    await page.goto(`${origin}/providers`)
    await page.getByRole('button', { name: 'Change history', exact: true }).click()
    await expect(page.getByRole('dialog')).toContainText('Browser history service')
    await expect(page.getByRole('dialog')).toContainText('Provider deleted')
  } finally {
    await stopProxy(upstream)
  }
})
