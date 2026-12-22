import assert from 'node:assert/strict'
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { registerHooks } from 'node:module'
import { tmpdir } from 'node:os'
import path from 'node:path'
import test from 'node:test'

import {
  createMemberLookup,
  exitMember,
  supportedProvider,
} from '../../src/utils/proxy-members.ts'
import {
  prepareStableCore,
  stableVersion,
  stableAssets,
} from '../mihomo-stable.mjs'

test('old sidecar is replaced only after a verified v1.19.35 download', async (t) => {
  assert.equal(stableVersion, 'v1.19.35')
  assert.equal(Object.keys(stableAssets).length, 11)
  const dir = await mkdtemp(path.join(tmpdir(), 'dinovpn-version-'))
  t.after(() => rm(dir, { recursive: true, force: true }))
  const dest = path.join(dir, 'verge-mihomo-test.exe')
  await writeFile(dest, 'old core')
  let requested
  await assert.rejects(
    prepareStableCore(dir, 'test', 'win32-x64', async (url, file) => {
      requested = url
      await writeFile(file, 'truncated')
    }),
    /SHA-256 mismatch/,
  )
  assert.ok(
    requested.endsWith('/v1.19.35/mihomo-windows-amd64-v2-v1.19.35.zip'),
  )
  assert.equal(await readFile(dest, 'utf8'), 'old core')
})

test('same-name nodes retain their own source within each group and nested exit', () => {
  assert.ok(supportedProvider('Inline'))
  assert.ok(!supportedProvider('Compatible'))
  const records = { local: { name: 'local' } }
  const lookup = createMemberLookup(
    records,
    {
      A: { proxies: [{ name: 'same', udp: true }, { name: 'local' }] },
      B: { proxies: [{ name: 'same', udp: false }] },
    },
    { first: ['A'], second: ['B'], multi: ['B', 'A'], empty: [] },
  )
  assert.equal(lookup('first', 'same').provider, 'A')
  assert.equal(lookup('second', 'same').provider, 'B')
  assert.equal(lookup('multi', 'same').udp, false)
  assert.equal(lookup('empty', 'same'), undefined)
  assert.equal(lookup('unknown', 'same'), undefined)
  assert.equal(lookup('first', 'local'), records.local)
  const members = { second: { same: lookup('second', 'same') } }
  assert.equal(
    exitMember({ records, members }, 'GLOBAL', {
      name: 'same',
      path: ['second', 'same'],
    }).provider,
    'B',
  )
})

test('VLESS XHTTP, IPv6 and malformed SS plugin data are recognized', async () => {
  // Resolve the same extensionless local imports as the frontend bundler.
  const hooks = registerHooks({
    resolve(specifier, context, next) {
      return next(
        specifier === './helpers' ? './helpers.ts' : specifier,
        context,
      )
    },
  })
  try {
    const { URI_VLESS } = await import('../../src/utils/uri-parser/vless.ts')
    const { URI_SS } = await import('../../src/utils/uri-parser/ss.ts')
    const proxy = URI_VLESS(
      'vless://00000000-0000-4000-a000-000000000000@[2001:db8::2]:443?type=xhttp&host=example.test&path=%2Fvpn&mode=auto&encryption=none#Test',
    )
    assert.equal(proxy.server, '2001:db8::2')
    assert.equal(proxy.network, 'xhttp')
    assert.deepEqual(proxy['xhttp-opts'], {
      host: 'example.test',
      path: '/vpn',
      mode: 'auto',
    })
    const ss = URI_SS(
      'ss://YWVzLTEyOC1nY206cGFzcw==@[2001:db8::1]:443?v2ray-plugin=not-valid#Test',
    )
    assert.equal(ss.server, '2001:db8::1')
    assert.deepEqual(ss['plugin-opts'], {})
  } finally {
    hooks.deregister()
  }
})
