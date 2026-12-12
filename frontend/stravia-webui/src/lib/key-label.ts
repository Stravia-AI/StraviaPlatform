/** Resolve display labels from the full scope before sorting or paging. Never include a key's secret. */
export function keyLabeler<T>(keys: readonly T[], nameOf: (key: T) => string, idOf: (key: T) => string) {
  const seen = new Set<string>()
  const duplicates = new Set<string>()
  for (const key of keys) {
    const name = nameOf(key)
    if (seen.has(name)) duplicates.add(name)
    else seen.add(name)
  }
  return (key: T) => {
    const name = nameOf(key)
    const id = idOf(key)
    return name && id && duplicates.has(name) ? name + ' · ' + id : name || id
  }
}
