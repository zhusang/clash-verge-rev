import { createHash } from 'node:crypto'
import fs from 'node:fs/promises'
import path from 'node:path'

import AdmZip from 'adm-zip'

// Digests of the official v2.8.2 release archives. Never reuse an installed
// executable or trust a cache entry just because its name matches.
const release = '2.8.2'
const digests = {
  'x86_64-pc-windows-msvc':
    'eb245d8d88061d3e546918904b4c93eca9c6c8e6cfb5e71b7b0c282d6ee09d59',
  'aarch64-pc-windows-msvc':
    '02344334085660f3f955a7e28974e59e985ff466d9f96e06d8716b58d73cd930',
  'i686-pc-windows-msvc':
    'ebce1d7393100509c46464ec751e3b9e785411c560fef2faad3cd0ed2bccac41',
}
const hash = (data) => createHash('sha256').update(data).digest('hex')

export function serviceRelease(manifest, target) {
  const version = manifest.match(
    /^clash_verge_service_ipc\s*=\s*\{[^}]*?version\s*=\s*"=?([^"]+)"/m,
  )?.[1]
  const host = target.replace(/-windows-gnu$/, '-windows-msvc')
  if (version !== release || !Object.hasOwn(digests, host)) {
    throw new Error(`No verified service build for ${version} / ${host}`)
  }
  const file = `clash-verge-service-ipc-v${version}-${host}.zip`
  return {
    file,
    digest: digests[host],
    url: `https://github.com/clash-verge-rev/clash-verge-service-ipc/releases/download/v${version}/${file}`,
  }
}

export async function prepareWindowsService(root, target, download, force) {
  const base = path.join(root, 'src-tauri')
  const manifest = await fs.readFile(path.join(base, 'Cargo.toml'), 'utf8')
  const { file, digest, url } = serviceRelease(manifest, target)
  const archive = path.join(root, 'node_modules', '.verge', file)
  const hooks = path.join(base, 'packages', 'windows', 'core-hashes.nsh')
  await fs.rm(hooks, { force: true })
  await fs.mkdir(path.dirname(archive), { recursive: true })
  let bytes = force ? null : await fs.readFile(archive).catch(() => null)
  if (!bytes || hash(bytes) !== digest) {
    await download(url, archive)
    bytes = await fs.readFile(archive)
  }
  if (hash(bytes) !== digest)
    throw new Error('Service archive SHA-256 mismatch')
  const zip = new AdmZip(bytes)
  const resources = path.join(base, 'resources')
  await fs.mkdir(resources, { recursive: true })
  for (const suffix of ['', '-install', '-uninstall']) {
    const name = `clash-verge-service${suffix}.exe`
    const data = zip.readFile(name)
    if (!data?.length) throw new Error(`Missing ${name} in service archive`)
    const dest = path.join(resources, name)
    const prev = await fs.readFile(dest).catch(() => null)
    if (!prev?.equals(data)) await fs.writeFile(dest, data)
  }
  const defines = []
  for (const [key, name] of [
    ['MIHOMO_SHA256', 'verge-mihomo'],
    ['MIHOMO_ALPHA_SHA256', 'verge-mihomo-alpha'],
  ]) {
    const core = path.join(base, 'sidecar', `${name}-${target}.exe`)
    const digest = hash(await fs.readFile(core))
    defines.push(`!define ${key} "${digest}"`)
  }
  await fs.writeFile(hooks, defines.join('\n') + '\n')
}
