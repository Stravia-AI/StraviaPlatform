import { expect, test } from 'bun:test'
import { chainNames } from '../src/lib/observation-chain-names'

const maple = 'MapleRidgeClearRiverStonePathOpen'
const other = 'MapleBrookWarmRiverStonePathOpen'
const third = 'MapleRidgeTallRiverStonePathOpen'

test('a repeated root shares its first word, independent of the number of interactions', () => {
  expect([...chainNames([maple, maple])]).toEqual([[maple, 'Maple']])
})

test('only extends names with a shared word prefix and is independent of page order', () => {
  expect(chainNames([maple, other]).get(maple)).toBe('MapleRidge')
  const ids = [maple, other, third, 'StoneRiver']
  const names = chainNames(ids)
  expect(ids.map((id) => names.get(id))).toEqual(['MapleRidgeClear', 'MapleBrook', 'MapleRidgeTall', 'Stone'])
  expect(chainNames(ids.toReversed())).toEqual(names)
})

test('custom and UUID roots have bounded safe names even with identical prefixes', () => {
  const ids = [
    '3fe36121-d230-40ba-940a-d65ba82292f1',
    '3fe36121-d230-40ba-940a-d65ba82292f2',
    '<script>',
    '\u202e',
    '中文',
    'root-a',
    'root-b',
  ]
  const names = chainNames(ids)
  expect(new Set(names.values()).size).toBe(ids.length)
  expect(chainNames(ids.toReversed())).toEqual(names)
  for (const label of names.values()) expect(label).toMatch(/^#[a-zA-Z0-9-]{1,12}$/)
})
