/** Follow the live policy chain. An unresolved group is not an exit node. */
export function resolveProxyExit(
  selected: string | undefined,
  records: Record<string, { now?: string; all?: unknown[] }> | undefined,
) {
  const path: string[] = []
  const seen = new Set<string>()
  let name = selected
  while (name && !seen.has(name)) {
    seen.add(name)
    path.push(name)
    const item = records?.[name]
    if (!item?.all) return { name, path }
    name = item.now
  }
  return { name: '', path }
}
