type Providers = Record<string, { proxies: IProxyItem[] } | undefined>
type Records = Record<string, IProxyItem>

export const supportedProvider = (vehicle?: string) =>
  ['HTTP', 'File', 'Inline'].includes(vehicle ?? '')

// An all[name] entry is scoped to its group's 'use' list, not the last
// provider returned by the API. Never invent a source for an ambiguous name.
export function createMemberLookup(
  records: Records,
  providers: Providers,
  sources: Record<string, string[]>,
) {
  const byName = new Map<string, Map<string, IProxyItem>>()
  for (const [provider, data] of Object.entries(providers)) {
    for (const proxy of data?.proxies ?? []) {
      const entries = byName.get(proxy.name) ?? new Map<string, IProxyItem>()
      entries.set(provider, { ...proxy, provider })
      byName.set(proxy.name, entries)
    }
  }
  return (group: string, name: string): IProxyItem | undefined => {
    // Older Alpha builds also flatten provider nodes into /proxies.
    const record = Object.hasOwn(records, name) ? records[name] : undefined
    const sourceName =
      record?.providerName ??
      (record as { 'provider-name'?: string } | undefined)?.['provider-name']
    if (record && !sourceName) return record
    const candidates = byName.get(name)
    if (!candidates) return record
    if (Object.hasOwn(sources, group)) {
      for (const source of sources[group]) {
        const match = candidates.get(source)
        if (match) return match
      }
      return
    }
    if (sourceName && candidates.has(sourceName))
      return candidates.get(sourceName)
    if (candidates.size === 1) return candidates.values().next().value
  }
}

export function exitMember(
  data: { members?: Record<string, Records>; records: Records } | undefined,
  group: string | undefined,
  exit: { name: string; path: string[] },
) {
  const parent = exit.path.at(-2) ?? group
  if (parent && data?.members?.[parent]?.[exit.name])
    return data.members[parent][exit.name]
  return data?.records?.[exit.name]
}
