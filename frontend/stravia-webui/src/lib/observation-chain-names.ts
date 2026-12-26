/** 仅作显示：以全部已加载可见根为范围，不能用短名代替原始 ID 定位或连线。 */
export function chainNames(rootIds: string[]): ReadonlyMap<string, string> {
  const counts = new Map<string, number>()
  const candidates = [...new Set(rootIds)].sort().map((id) => {
    const words = id.length <= 49 && /^(?:[A-Z][a-z]+){2,7}$/.test(id) ? id.match(/[A-Z][a-z]+/g) : null
    let prefix = ''
    const labels = words
      ? words.map((word) => (prefix += word))
      : [`#${id.replace(/[^A-Za-z0-9]/g, '').slice(0, 8) || 'ID'}`]
    for (const label of labels) counts.set(label, (counts.get(label) ?? 0) + 1)
    return { id, labels }
  })
  const assigned = new Map<string, number>()
  return new Map(
    candidates.map(({ id, labels }) => {
      const unique = labels.find((label) => counts.get(label) === 1)
      if (unique) return [id, unique]
      const base = labels[labels.length - 1]
      const index = (assigned.get(base) ?? 0) + 1
      assigned.set(base, index)
      return [id, `${base}-${index}`]
    }),
  )
}
