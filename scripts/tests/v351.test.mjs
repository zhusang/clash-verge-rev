import assert from 'node:assert/strict'
import { mkdtemp, mkdir, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'
import test from 'node:test'

import { resolveProxyExit } from '../../src/utils/proxy-exit.ts'
import { prepareWindowsService, serviceRelease } from '../windows-service.mjs'

const manifest = await readFile(
  new URL('../../src-tauri/Cargo.toml', import.meta.url),
  'utf8',
)
const target = 'x86_64-pc-windows-msvc'

test('GLOBAL and DIRECT take precedence over a different rule group', () => {
  const records = {
    GLOBAL: { now: 'DIRECT', all: ['DIRECT', 'Proxy'] },
    Proxy: { now: 'HK', all: ['HK'] },
    HK: {},
    DIRECT: {},
  }
  assert.equal(resolveProxyExit(records.GLOBAL.now, records).name, 'DIRECT')
  assert.equal(resolveProxyExit('Proxy', records).name, 'HK')
  assert.equal(resolveProxyExit('REJECT', records).name, 'REJECT')
})

test('nested policies resolve to a leaf and loops never invent an exit', () => {
  const records = {
    Proxy: { now: 'Auto', all: ['Auto'] },
    Auto: { now: 'Tokyo', all: ['Tokyo'] },
  }
  assert.deepEqual(resolveProxyExit('Proxy', records), {
    name: 'Tokyo',
    path: ['Proxy', 'Auto', 'Tokyo'],
  })
  records.Auto.now = 'Proxy'
  assert.equal(resolveProxyExit('Proxy', records).name, '')
  assert.equal(resolveProxyExit('empty', { empty: { all: [] } }).name, '')
  assert.equal(resolveProxyExit(undefined).name, '')
})

test('service packages are pinned to the IPC release and Windows architecture', () => {
  const hashes = new Set()
  for (const arch of ['x86_64', 'aarch64', 'i686']) {
    const build = serviceRelease(manifest, arch + '-pc-windows-msvc')
    assert.ok(build.url.includes('/v2.8.2/'))
    assert.match(build.digest, /^[a-f0-9]{64}$/)
    hashes.add(build.digest)
  }
  assert.equal(hashes.size, 3)
  assert.deepEqual(
    serviceRelease(manifest, target),
    serviceRelease(manifest, 'x86_64-pc-windows-gnu'),
  )
  assert.throws(() =>
    serviceRelease(manifest.replaceAll('2.8.2', '2.2.0'), target),
  )
  assert.throws(() => serviceRelease(manifest, 'x86_64-unknown-linux-gnu'))
})

test('a stale service cache is downloaded again and a corrupt download fails closed', async (t) => {
  const root = await mkdtemp(path.join(tmpdir(), 'dinovpn-service-test-'))
  t.after(() => rm(root, { recursive: true, force: true }))
  const cache = path.join(root, 'node_modules', '.verge')
  const base = path.join(root, 'src-tauri')
  const hooks = path.join(base, 'packages', 'windows', 'core-hashes.nsh')
  await mkdir(path.dirname(hooks), { recursive: true })
  await mkdir(cache, { recursive: true })
  await writeFile(path.join(base, 'Cargo.toml'), manifest)
  await writeFile(hooks, 'stale')
  const build = serviceRelease(manifest, target)
  await writeFile(path.join(cache, build.file), 'stale')
  let calls = 0
  await assert.rejects(
    prepareWindowsService(root, target, async (url, dest) => {
      assert.equal(url, build.url)
      calls++
      await writeFile(dest, 'corrupt')
    }),
    /SHA-256 mismatch/,
  )
  assert.equal(calls, 1)
  await assert.rejects(readFile(hooks), { code: 'ENOENT' })
  await assert.rejects(
    readFile(path.join(base, 'resources', 'clash-verge-service.exe')),
    { code: 'ENOENT' },
  )
})
