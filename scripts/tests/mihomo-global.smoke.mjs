// Run with Node 24 and MIHOMO_BIN set to the bundled stable or alpha core.
// Every socket and test destination stays on loopback. No system proxy or TUN.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { once } from 'node:events'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import http from 'node:http'
import { tmpdir } from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { setTimeout as sleep } from 'node:timers/promises'

import { resolveProxyExit } from '../../src/utils/proxy-exit.ts'

const host = '127.0.0.1'

async function responder(t, label) {
  const server = http.createServer((_req, res) => res.end(label))
  server.on('connect', (_req, socket) => {
    // Mihomo tunnels HTTP through the configured proxy via CONNECT.
    socket.write('HTTP/1.1 200 Connection Established\r\n\r\n')
    socket.once('data', () => {
      socket.end(
        'HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: ' +
          label.length +
          '\r\n\r\n' +
          label,
      )
    })
  })
  server.listen(0, host)
  await once(server, 'listening')
  t.after(() => {
    server.closeAllConnections()
    server.close()
  })
  return server
}

function fetchThrough(port, destination) {
  return new Promise((resolve, reject) => {
    const req = http.get(
      {
        host,
        port,
        path: destination,
        agent: false,
        headers: { Host: new URL(destination).host },
      },
      (res) => {
        let data = ''
        res.setEncoding('utf8')
        res.on('data', (chunk) => {
          data += chunk
        })
        res.on('end', () => resolve(data))
      },
    )
    req.setTimeout(3000, () =>
      req.destroy(new Error('Local request timed out')),
    )
    req.on('error', reject)
  })
}

test('real core GLOBAL response and displayed exit agree', {
  skip: !process.env.MIHOMO_BIN,
  timeout: 20000,
}, async (t) => {
  const dir = await mkdtemp(path.join(tmpdir(), 'dinovpn-core-test-'))
  const direct = await responder(t, 'DIRECT')
  const node = await responder(t, 'HK')
  const api = await responder(t, 'reserved')
  const proxy = await responder(t, 'reserved')
  const controller = host + ':' + api.address().port
  const port = proxy.address().port
  const secret = randomUUID()
  const config = {
    port,
    mode: 'global',
    secret,
    'external-controller': controller,
    'allow-lan': false,
    'bind-address': host,
    'log-level': 'silent',
    'geo-auto-update': false,
    tun: { enable: false },
    dns: { enable: false },
    proxies: [
      { name: 'HK', type: 'http', server: host, port: node.address().port },
    ],
    'proxy-groups': [{ name: 'Proxy', type: 'select', proxies: ['HK'] }],
    rules: ['MATCH,DIRECT'],
  }
  await writeFile(path.join(dir, 'config.yaml'), JSON.stringify(config))
  await Promise.all(
    [api, proxy].map(
      (server) => new Promise((resolve) => server.close(resolve)),
    ),
  )
  const child = spawn(process.env.MIHOMO_BIN, ['-d', dir], {
    windowsHide: true,
    stdio: 'ignore',
  })
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) {
      const exited = once(child, 'exit')
      child.kill()
      await exited
    }
    await rm(dir, { recursive: true, force: true })
  })
  const call = (route, method = 'GET', payload) =>
    fetch('http://' + controller + route, {
      method,
      body: payload ? JSON.stringify(payload) : undefined,
      headers: {
        authorization: 'Bearer ' + secret,
        'content-type': 'application/json',
      },
      signal: AbortSignal.timeout(2000),
    })
  for (let i = 0; i < 60; i++) {
    if (child.exitCode !== null) assert.fail('Core failed to start')
    if (
      await call('/version')
        .then((r) => r.ok)
        .catch(() => false)
    )
      break
    await sleep(100)
  }
  const destination = 'http://' + host + ':' + direct.address().port + '/test'
  for (const policy of ['DIRECT', 'Proxy', 'REJECT']) {
    assert.ok((await call('/proxies/GLOBAL', 'PUT', { name: policy })).ok)
    const { proxies } = await (await call('/proxies')).json()
    const exit = resolveProxyExit(proxies.GLOBAL.now, proxies)
    t.diagnostic('GLOBAL → ' + exit.path.join(' → '))
    assert.equal(exit.name, policy === 'Proxy' ? 'HK' : policy)
    if (policy === 'REJECT') {
      const result = await fetchThrough(port, destination).catch(() => '')
      assert.ok(!['DIRECT', 'HK'].includes(result))
    } else {
      assert.equal(await fetchThrough(port, destination), exit.name)
    }
  }
  assert.ok((await call('/configs', 'PATCH', { mode: 'rule' })).ok)
  assert.equal((await (await call('/configs')).json()).mode, 'rule')
  assert.equal(await fetchThrough(port, destination), 'DIRECT')
  assert.ok(!(await call('/proxies/GLOBAL', 'PUT', { name: 'missing' })).ok)
})
