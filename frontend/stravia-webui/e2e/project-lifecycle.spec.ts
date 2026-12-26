import { expect, test } from '@playwright/test'
import { prepareApp } from './prepare-app'

test('project governance distinguishes spend from quota and explains blockers without reporting a deletion', async ({
  page,
}) => {
  await prepareApp(page)
  const project = {
    id: 'team',
    name: 'Team',
    description: '',
    is_default: false,
    is_enabled: true,
    api_key_count: 0,
    rpm_limit: 42,
    spend_limit: '50',
    spend_available: '37.75',
    spend: { spent: '12.25', reset_at: null },
    allow_all_models: true,
    model_ids: [],
    feature_overrides: {},
  }
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({
      json: {
        data: {
          items: [
            { ...project, id: 'default', name: 'Protected', is_default: true },
            { ...project, id: 'keys', name: 'Assigned', api_key_count: 2 },
            project,
          ],
          total: 3,
        },
      },
    }),
  )
  await page.route('**/api/v1/projects/team', (route) =>
    route.request().method() === 'DELETE'
      ? route.fulfill({
          status: 409,
          json: {
            code: 'resource_in_use',
            error: 'project is still referenced',
            params: {
              blockers: [{ kind: 'extension', id: 'shared', label: 'Archive', detail: 'Detach the shared collection' }],
            },
          },
        })
      : route.fulfill({ json: { data: project } }),
  )
  await page.goto('/admin/projects')
  const team = page.getByRole('row').filter({ has: page.getByRole('link', { name: 'Team', exact: true }) })
  await expect(team).toContainText('$12.25')
  await expect(team).toContainText('$50.00')
  await page.getByRole('button', { name: 'More actions for Protected' }).click()
  await expect(page.getByText(/default project cannot be deleted/)).toBeVisible()
  await expect(page.getByRole('menuitem', { name: 'Delete project' })).toHaveCount(0)
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: 'More actions for Assigned' }).click()
  await page.getByRole('menuitem', { name: 'Delete project' }).click()
  const dialog = page.getByRole('alertdialog')
  await expect(dialog).toContainText('Reassign or delete all 2 API keys')
  await expect(dialog.getByRole('link', { name: 'Manage project API keys' })).toHaveAttribute(
    'href',
    '/projects/keys/api-keys',
  )
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: 'More actions for Team' }).click()
  await page.getByRole('menuitem', { name: 'Delete project' }).click()
  await dialog.getByRole('textbox').fill('Team')
  await dialog.getByRole('button', { name: 'Delete project' }).click()
  await expect(dialog).toContainText('Archive')
  await expect(dialog).toContainText('Detach the shared collection')
  await expect(dialog.getByRole('link', { name: 'Open workspace' })).toHaveAttribute('href', '/projects/team')
  await expect(page.getByText('Project deleted', { exact: true })).toHaveCount(0)
  await page.keyboard.press('Escape')
  await expect(team).toBeVisible()
})
