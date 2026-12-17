import { describe, expect, test } from 'bun:test'

import { settingsGroups, resolveSettingsGroup, settingsGroupHref } from '../src/lib/settings-groups'

describe('settings groups', () => {
  test('personal settings cannot be selected through the system settings address', () => {
    expect(resolveSettingsGroup('account')).toBe('general')
  })

  test('missing and unknown values fall back to general', () => {
    for (const value of [null, '', 'billing', 'Network']) expect(resolveSettingsGroup(value)).toBe('general')
  })

  test('available values resolve to themselves', () => {
    for (const group of settingsGroups) expect(resolveSettingsGroup(group)).toBe(group)
  })

  test('hrefs link directly to a group with an optional section anchor', () => {
    expect(settingsGroupHref('general')).toBe('/admin/settings?view=general')
    expect(settingsGroupHref('network')).toBe('/admin/settings?view=network')
    expect(settingsGroupHref('network', 'client')).toBe('/admin/settings?view=network#client')
  })
})
