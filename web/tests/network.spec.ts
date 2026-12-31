import { expect, test, type APIRequestContext, type Page } from '@playwright/test'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import {
  agentFixture,
  call,
  json,
  responses,
  say,
  scriptedTurns,
  startHost,
  type Project,
} from './agent-fixture'
import { binary } from './workspace'

// Deliberately use the same port number for HTTP and UDP. The monitor's
// browser server stays on 8080 and never serves these private endpoints.
const monitor = String.raw`set -e
touch /data/draft
echo '<h1>Monitor</h1>' > index.html
cat > worker.py <<'PY'
import asyncio, base64, hashlib, json, socket
from pathlib import Path

seen = Path("/data/received")
draft = Path("/data/draft").exists()
starts = Path("/data/starts")
requests = Path("/data/requests")
with starts.open("ab") as log:
    log.write(b"x")

async def status(reader, writer):
    try:
        headers = await reader.readuntil(b"\r\n\r\n")
        if headers.startswith(b"GET /stream "):
            key = next(line.split(b":", 1)[1].strip() for line in headers.splitlines()
                       if line.lower().startswith(b"sec-websocket-key:"))
            accept = base64.b64encode(hashlib.sha1(key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
            writer.write(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n"
                         b"Connection: Upgrade\r\nSec-WebSocket-Accept: " + accept +
                         b"\r\n\r\n\x81\x05ready\x88\x00")
        else:
            with requests.open("ab") as log:
                log.write(b"x")
            data = json.dumps(dict(draft=draft, requests=requests.stat().st_size, starts=starts.stat().st_size,
                                   readings=seen.stat().st_size if seen.exists() else 0))
            writer.write(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n"
                         + data.encode())
        await writer.drain()
    finally:
        writer.close()

async def transfer(reader, writer):
    writer.write(b"ready")
    await writer.drain()
    digest = hashlib.sha256()
    while chunk := await reader.read(65536):
        digest.update(chunk)
    writer.write(digest.digest())
    await writer.drain()
    writer.close()

async def main():
    http = await asyncio.start_server(status, "127.0.0.1", 9000)
    upload = await asyncio.start_server(transfer, "127.0.0.1", 9001)
    # A cold VM can be ready to serve the browser before its UDP job binds.
    await asyncio.sleep(1.5)
    loop = asyncio.get_running_loop()
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.bind(("127.0.0.1", 9000))
        sock.setblocking(False)
        while True:
            data, peer = await loop.sock_recvfrom(sock, 65535)
            with seen.open("ab") as log:
                log.write(b"x")
            if data == b"one-way":
                continue
            # Replies to two simultaneous senders should return out of order.
            if data == b"first":
                loop.call_later(0.5, sock.sendto, data, peer)
            else:
                sock.sendto(data, peer)

asyncio.run(main())
PY
cat > lumi.json <<'JSON'
{"jobs":["python3 worker.py"],"exports":{
  "status":{"protocol":"tcp","port":9000},
  "readings":{"protocol":"udp","port":9000},
  "upload":{"protocol":"tcp","port":9001}
}}
JSON`

// All cross-VM traffic uses Node's standard sockets. No request or packet
// retries. The browser only talks to the meter, never directly to the monitor.
function meter(project: string) {
  return String.raw`set -e
cat > server.mjs <<'JS'
import { createHash } from 'node:crypto'
import { createSocket } from 'node:dgram'
import { lookup } from 'node:dns/promises'
import { once } from 'node:events'
import { readFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { createConnection } from 'node:net'

async function reading(data, timeout = 60000) {
  const socket = createSocket('udp4')
  try {
    const connected = once(socket, 'connect')
    socket.connect(19000, 'sensor.lumi')
    await connected
    if (!data) return socket.remoteAddress()
    if (data.toString() === 'one-way') {
      await new Promise((resolve, reject) => socket.send(data, err => err ? reject(err) : resolve()))
      return 'sent'
    }
    const message = once(socket, 'message', { signal: AbortSignal.timeout(timeout) })
    socket.send(data)
    const [reply] = await message
    return reply.equals(data) ? reply.length : 'wrong reply'
  } finally {
    socket.close()
  }
}

async function status(host = 'monitor') {
  const start = performance.now()
  const response = await fetch('http://' + host + '.lumi:19000/status', {
    signal: AbortSignal.timeout(60000), headers: { connection: 'close' }
  })
  const report = await response.json()
  return { ...report, ms: performance.now() - start }
}

async function transfer() {
  const file = createConnection(19001, 'upload.lumi')
  file.setTimeout(60000, () => file.destroy(Error('transfer timed out')))
  try {
    const digest = createHash('sha256')
    const reply = []
    let ready = Buffer.alloc(0)
    for await (const chunk of file) {
      if (ready.length < 5) {
        ready = Buffer.concat([ready, chunk])
        if (ready.length < 5) continue
        if (ready.toString() !== 'ready') throw Error('invalid greeting')
        for (let i = 0; i < 19; i++) {
          const block = Buffer.alloc(65537, i)
          digest.update(block)
          if (!file.write(block)) await once(file, 'drain')
        }
        file.end()
      } else reply.push(chunk)
    }
    return Buffer.concat(reply).equals(digest.digest())
  } finally {
    file.destroy()
  }
}

async function run(action) {
  if (action === 'lookup') return [await lookup('monitor.lumi'), await reading()]
  if (action === 'route') {
    const boot = readFileSync('/proc/sys/kernel/random/boot_id', 'utf8').trim()
    const hosts = readFileSync('/etc/hosts', 'utf8').split(/\s+/)
    const names = ['monitor', 'indoor'].filter(name => hosts.includes(name + '.lumi'))
    if (names.length !== 1) throw Error('Unexpected aliases: ' + names)
    const { address } = await lookup(names[0] + '.lumi')
    const { draft } = await status(names[0])
    return { boot, name: names[0], address, draft }
  }
  if (action === 'status') return status()
  if (action === 'mismatch') return status('wrong')
  if (action === 'udp') return reading(Buffer.from('42W'))
  if (action === 'quiet') return reading(Buffer.from('blocked'), 1500)
  if (action === 'one-way') return reading(Buffer.from('one-way'))
  if (action === 'parallel') return Promise.all([
    reading(Buffer.from('first')), reading(Buffer.from('second')), status(), status()
  ])
  if (action === 'sizes') {
    const sizes = []
    for (const size of [0, 1024, 2048, 65507]) {
      sizes.push(await reading(Buffer.from(Array.from({ length: size }, (_, i) => i % 256))))
    }
    return sizes
  }
  if (action === 'upload') return transfer()
  if (action === 'websocket') {
    const socket = new WebSocket('ws://monitor.lumi:19000/stream')
    try {
      const [event] = await once(socket, 'message', { signal: AbortSignal.timeout(45000) })
      return event.data
    } finally {
      socket.close()
    }
  }
  throw Error('unknown command')
}

createServer(async (req, res) => {
  if (req.method !== 'POST') {
    res.setHeader('content-type', 'text/html')
    return res.end('<h1>Meter</h1>')
  }
  res.setHeader('content-type', 'application/json')
  try { res.end(JSON.stringify(await run(req.url.slice(1)))) }
  catch (err) { res.end(JSON.stringify({ error: err.cause?.message || err.message })) }
}).listen(Number(process.env.PORT), '0.0.0.0')
JS
cat > lumi.json <<'JSON'
{"start":"node server.mjs","imports":{
  "monitor":{"project":"${project}","service":"status","protocol":"tcp","port":19000},
  "sensor":{"project":"${project}","service":"readings","protocol":"udp","port":19000},
  "upload":{"project":"${project}","service":"upload","protocol":"tcp","port":19001},
  "wrong":{"project":"${project}","service":"readings","protocol":"tcp","port":19000}
}}
JSON`
}

const wait = { timeout: 45000, intervals: [250, 500, 1000] }

function inspect(owner: APIRequestContext, base: string, id: string) {
  return async () => {
    const snapshot = await json(await owner.get(base + '/api/network'))
    return snapshot.apps.find((app: { id: string }) => app.id === id)
  }
}

async function prepare(
  owner: APIRequestContext,
  base: string,
  turn: ReturnType<typeof scriptedTurns>,
) {
  async function create(title: string, script: string, provider?: Project) {
    const project: Project = await json(
      await owner.post(base + '/api/projects', {
        data: { title, description: '', starter: 'blank' },
      }),
    )
    const state = await json(
      await owner.post(base + '/api/projects/' + project.id + '/runtime', {
        data: { action: 'network-off' },
        timeout: 120000,
      }),
    )
    expect(state.network).toBe(false)
    const { last } = await turn(
      project,
      'Build the ' + title,
      ...(provider ? [() => call('discover_services', {})] : []),
      (input) => {
        if (provider) {
          expect(input).toContain(provider.id)
          expect(input).toContain('readings')
          expect(input).toContain('udp')
        }
        return call('bash', { command: script })
      },
      () => say('Ready.'),
    )
    expect(last.warning).toBeFalsy()
    return project
  }
  const receiver = await create('Monitor', monitor)
  const caller = await create('Meter', meter(receiver.id), receiver)
  return { receiver, caller }
}

function invoke(page: Page, action: string) {
  return page.evaluate(async (action) => {
    const response = await fetch('/' + action, { method: 'POST' })
    if (!response.ok) throw Error(response.status + ' ' + (await response.text()))
    return response.json()
  }, action)
}

test('TCP and UDP wake a private service, preserve message boundaries and follow publication scope', async ({
  page,
  browser,
}) => {
  const { dir, auth, base, owner, runtime, turn, command, restart, close } =
    await agentFixture(page)
  test.setTimeout(900000)
  async function open(app: { id: string }) {
    await page.goto(base + '/auth/app/' + app.id, { timeout: 120000 })
    await expect(page.getByRole('heading')).toHaveText('Meter')
    expect(new URL(page.url()).hostname).toBe(app.id + '.localhost')
  }
  const run = (action: string) => invoke(page, action)

  try {
    await restart()
    await page.goto(base + '/auth/login')
    const { receiver, caller } = await prepare(owner, base, turn)
    const state = inspect(owner, base, receiver.id)
    async function suspend() {
      expect((await runtime(receiver, 'suspend')).state).toBe('suspended')
      await expect.poll(state, wait).toMatchObject({ state: 'sleeping', tcp: 0, udp: 0 })
    }
    await open(caller)
    await test.step('one TCP request wakes the monitor and reaches it once', async () => {
      expect(await state()).toMatchObject({
        exports: {
          status: { protocol: 'tcp', port: 9000 },
          readings: { protocol: 'udp', port: 9000 },
        },
      })
      async function measure(requests: number) {
        const start = performance.now()
        const report = await run('status')
        const elapsed = performance.now() - start
        expect(report).toMatchObject({ draft: true, requests, readings: 0 })
        return { nodeMs: report.ms, browserMs: elapsed }
      }
      await measure(1)
      const warm = [await measure(2), await measure(3), await measure(4)]
      await suspend()
      // The app proxy must reject a guest-only name before resolving a VM.
      for (const host of ['monitor.lumi:19000', 'sensor.lumi:19000']) {
        const response = await owner.get(base + '/', { headers: { Host: host } })
        expect(response.status()).toBe(403)
      }
      const [tcp, udp] = await run('lookup')
      expect(tcp.address).toMatch(/^127\./)
      expect(udp.address).toMatch(/^127\./)
      expect(await state()).toMatchObject({ state: 'sleeping' })
      const suspended = await measure(5)
      console.log('HTTP timing in ms', JSON.stringify({ warm, suspended }))
      expect(await state()).toMatchObject({ state: 'running', wakeMs: expect.any(Number) })
    })

    await test.step('a single datagram wakes the monitor and gets a reply', async () => {
      await suspend()
      expect(await run('udp')).toBe(3)
      expect(await state()).toMatchObject({ state: 'running', udp: 1 })
      expect(await run('status')).toMatchObject({ draft: true, readings: 1 })
    })

    await test.step('preserve UDP boundaries and expire inactive return paths', async () => {
      expect(await run('sizes')).toEqual([0, 1024, 2048, 65507])
      await expect.poll(state, wait).toMatchObject({ state: 'running', udp: 0 })
      await suspend()
      expect(await run('one-way')).toBe('sent')
      // Inspect the host before requesting status so the HTTP request cannot mask a lost wake.
      await expect.poll(state, wait).toMatchObject({ state: 'running', udp: 1 })
      await expect.poll(() => run('status'), wait).toMatchObject({ readings: 6 })
    })

    await test.step('a WebSocket and a server-first upload can each wake the VM', async () => {
      await suspend()
      expect(await run('websocket')).toBe('ready')
      await suspend()
      expect(await run('upload')).toBe(true)
      await expect.poll(state, wait).toMatchObject({ tcp: 0 })
    })

    await test.step('reject wrong protocols and isolate parallel replies', async () => {
      await suspend()
      expect(await run('mismatch')).toMatchObject({ error: expect.any(String) })
      expect(await state()).toMatchObject({ state: 'sleeping' })
      expect(await run('parallel')).toMatchObject([5, 6, { draft: true }, { draft: true }])
      expect(await run('status')).toMatchObject({ readings: 8 })
    })

    await test.step('a browser, two TCP requests and two datagrams share a cold boot', async () => {
      const { starts } = await run('status')
      await page.goto('about:blank')
      await restart()
      await page.goto(base + '/auth/login')
      await open(caller)
      expect(await state()).toMatchObject({ state: 'sleeping' })
      const visit = await page.context().newPage()
      try {
        const [reports] = await Promise.all([
          run('parallel'),
          visit.goto(base + '/auth/app/' + receiver.id, { timeout: 120000 }),
        ])
        await expect(visit.getByRole('heading')).toHaveText('Monitor')
        expect(reports).toMatchObject([5, 6, { starts: starts + 1 }, { starts: starts + 1 }])
        expect(await run('status')).toMatchObject({ starts: starts + 1, readings: 10 })
      } finally {
        await visit.close()
      }
    })

    await test.step('an explicit Stop survives a host restart and rejects both protocols', async () => {
      await runtime(receiver, 'stop')
      await page.goto('about:blank')
      await restart()
      await page.goto(base + '/auth/login')
      await open(caller)
      expect(await run('status')).toMatchObject({ error: expect.any(String) })
      expect(await run('quiet')).toMatchObject({ error: expect.any(String) })
      expect(await state()).toMatchObject({ state: 'stopped' })
      await runtime(receiver, 'start')
    })

    await test.step('a cold UDP wake waits for the delayed listener without replaying stale traffic', async () => {
      await page.goto('about:blank')
      await restart()
      await page.goto(base + '/auth/login')
      await open(caller)
      expect(await state()).toMatchObject({ state: 'sleeping' })
      const start = performance.now()
      expect(await run('udp')).toBe(3)
      console.log('Cold UDP reply in ms', performance.now() - start)
      expect(await state()).toMatchObject({ state: 'running' })
      expect(await run('status')).toMatchObject({ draft: true, readings: 11 })
    })

    await test.step('network discovery is private to the owner', async () => {
      const bob = await browser.newPage()
      try {
        const url = base + '/api/network'
        expect((await bob.request.get(url)).status()).toBe(401)
        auth.username = 'Bob'
        await bob.goto(base + '/auth/login')
        expect(await json(await bob.request.get(url))).toMatchObject({ apps: [] })
      } finally {
        auth.username = 'Alice'
        await bob.close()
      }
    })

    await test.step('published imports resolve only to the active publication', async () => {
      await suspend()
      const source = await command(caller, 'publish')
      await runtime(caller, 'stop')
      await open(source)
      expect(await run('status')).toMatchObject({ error: expect.any(String) })
      expect(await state()).toMatchObject({ state: 'sleeping' })
      const dest = await command(receiver, 'publish')
      await runtime(receiver, 'stop')
      const live = inspect(owner, base, dest.id)
      expect(new Set([receiver.id, caller.id, source.id, dest.id]).size).toBe(4)
      expect(await live()).toMatchObject({ published: true, active: true })
      expect(await run('status')).toMatchObject({ draft: false, readings: 0 })
      await page.goto('about:blank')
      await restart()
      await page.goto(base + '/auth/login')
      await open(source)
      expect(await live()).toMatchObject({ state: 'sleeping' })
      expect(await run('udp')).toBe(3)
      expect(await run('status')).toMatchObject({ draft: false, readings: 1 })

      // Reject a new route after the candidate starts, then confirm that
      // real traffic and discovery both use the previous release again.
      await turn(
        receiver,
        'Move the status service to port 9002',
        () =>
          call('bash', {
            command: `sed -i 's/9000/9002/g' lumi.json worker.py`,
          }),
        () => say('Moved.'),
      )
      expect(await state()).toMatchObject({ exports: { status: { port: 9002 } } })
      const { DatabaseSync } = await import('node:sqlite')
      const db = new DatabaseSync(join(dir, 'lumi.sqlite3'))
      try {
        db.exec(`CREATE TRIGGER reject_route BEFORE UPDATE ON publications
          BEGIN SELECT RAISE(ABORT, 'reject route'); END`)
        const rejected = await owner.post(base + '/api/projects/' + receiver.id + '/publish', {
          data: { revision: receiver.revision },
          timeout: 180000,
        })
        expect(rejected.status()).toBe(500)
      } finally {
        db.exec('DROP TRIGGER IF EXISTS reject_route')
        db.close()
      }
      await runtime(receiver, 'stop')
      expect(await live()).toMatchObject({ active: true, exports: { status: { port: 9000 } } })
      expect(await run('status')).toMatchObject({ draft: false, readings: 1 })
      await command(receiver, 'unpublish')
      expect(await run('status')).toMatchObject({ error: expect.any(String) })
      expect(await run('quiet')).toMatchObject({ error: expect.any(String) })
      expect(await state()).toMatchObject({ state: 'stopped' })
    })

    await test.step('editing and undoing an import rebinds the alias on the same VM', async () => {
      await runtime(receiver, 'start')
      await open(caller)
      const original = await run('route')
      expect(original).toMatchObject({
        boot: expect.stringMatching(/^[a-f0-9-]{36}$/),
        name: 'monitor',
        address: expect.stringMatching(/^127\./),
        draft: true,
      })
      const { last } = await turn(
        caller,
        'Rename the monitor import to indoor',
        () => call('bash', { command: `sed -i 's/"monitor":/"indoor":/' lumi.json` }),
        () => say('Renamed.'),
      )
      expect(last.warning).toBeFalsy()
      const renamed = await run('route')
      expect(renamed).toMatchObject({ boot: original.boot, name: 'indoor', draft: true })
      expect(renamed.address).toMatch(/^127\./)
      expect(renamed.address).not.toBe(original.address)

      const restored = await command(caller, 'undo')
      expect(restored.app.version).toBe(last.app.version + 1)
      expect(await run('route')).toEqual(original)
    })
  } finally {
    await close()
  }
})

// The loopback model and OIDC fixtures require a debug binary. Seed an
// anonymous pair there, then run only the release host against those disks.
test('release executable wakes both offline services on disposable disks', async ({ request }) => {
  test.skip(
    process.env.LUMI_KVM_TEST !== '1' || binary.includes('/debug/'),
    'Requires KVM and a release executable',
  )
  test.setTimeout(360000)
  const dir = await mkdtemp(join(tmpdir(), 'ln-'))
  const model = await responses()
  let host: Awaited<ReturnType<typeof startHost>> | undefined
  try {
    const executable = resolve(process.env.LUMI_SEED_BIN ?? '../target/debug/lumi')
    const seed = await startHost(dir, { executable, model: model.url })
    const { caller, receiver } = await prepare(
      request,
      seed.base,
      scriptedTurns(request, seed.base, model),
    ).finally(seed.shutdown)
    host = await startHost(dir, { idleSeconds: 6 })
    const base = host.base
    const state = inspect(request, base, receiver.id)
    const invoke = async (name: string) =>
      json(
        await request.post(base + '/' + name, {
          headers: { Host: caller.id + '.localhost:' + new URL(base).port },
          timeout: 120000,
        }),
      )
    expect(await state()).toMatchObject({ state: 'sleeping' })
    expect(await invoke('udp')).toBe(3)
    expect(await state()).toMatchObject({ state: 'running', udp: 1 })
    await expect.poll(state, wait).toMatchObject({ state: 'sleeping' })
    expect(await invoke('status')).toMatchObject({ draft: true, readings: 1 })
    expect(await state()).toMatchObject({ state: 'running' })
  } finally {
    model.close()
    await host?.shutdown()
    await rm(dir, { recursive: true, force: true })
  }
})

// Two peers hold HTTP calls open in opposite directions. The second export
// stays unbound until explicitly opened, so Stop can race listener setup
// deterministically without relying on a particular machine's boot speed.
test('crossed service calls cancel independently and Stop revokes a pending dial', async ({
  page,
}) => {
  const { base, owner, runtime, turn, restart, close } = await agentFixture(page)
  const other = await page.context().newPage()

  async function create(title: string): Promise<Project> {
    return json(
      await owner.post(base + '/api/projects', {
        data: { title, description: '', starter: 'blank' },
      }),
    )
  }

  async function start(tab: Page, project: Project, peer: Project) {
    await runtime(project, 'network-off')
    const { last } = await turn(
      project,
      'Listen for calls from the other app',
      () =>
        call('bash', {
          command: `set -e
cat > server.mjs <<'JS'
import { createServer } from 'node:http'
const name = '${project.id}'
const calls = new Set()
const cancel = new AbortController()
let count = 0
createServer((req, res) => {
  calls.add(res)
  res.on('close', () => calls.delete(res))
}).listen(9000, '127.0.0.1')
createServer(async (req, res) => {
  const done = value => res.end(JSON.stringify(value))
  if (req.url === '/waiting') return done(calls.size)
  if (req.url === '/cancel') {
    cancel.abort()
    return done(true)
  }
  if (req.url === '/release') {
    for (const call of calls) call.end(name)
    return done(true)
  }
  if (req.url === '/bind') {
    createServer((_, reply) => reply.end(String(++count)))
      .listen(9001, '127.0.0.1', () => done(true))
    return
  }
  if (req.url === '/hold' || req.url === '/late') {
    const hold = req.url === '/hold'
    const timeout = AbortSignal.timeout(60000)
    const signal = hold ? AbortSignal.any([cancel.signal, timeout]) : timeout
    try {
      const target = hold ? 'peer.lumi:19000' : 'late.lumi:19001'
      const answer = await fetch('http://' + target, { signal, headers: { connection: 'close' } })
      done(await answer.text())
    } catch {
      done(signal.aborted ? signal.reason.name : 'disconnected')
    }
    return
  }
  res.writeHead(200, { 'Content-Type': 'text/html' }).end('<h1>Peer</h1>')
}).listen(8080, '0.0.0.0')
JS
cat > lumi.json <<'JSON'
{"start":"node server.mjs",
 "exports":{"hold":{"protocol":"tcp","port":9000},"late":{"protocol":"tcp","port":9001}},
 "imports":{"peer":{"project":"${peer.id}","service":"hold","protocol":"tcp","port":19000},
            "late":{"project":"${peer.id}","service":"late","protocol":"tcp","port":19001}}}
JSON`,
        }),
      () => say('Ready.'),
    )
    expect(last.warning).toBeFalsy()
    await tab.goto(base + '/auth/app/' + project.id, { timeout: 120000 })
    await expect(tab.getByRole('heading')).toHaveText('Peer')
  }

  try {
    await restart()
    await page.goto(base + '/auth/login')
    const a = await create('North')
    const b = await create('South')
    await start(page, a, b)
    await start(other, b, a)
    const north = inspect(owner, base, a.id)
    const south = inspect(owner, base, b.id)
    const both = (action: string) => Promise.all([invoke(page, action), invoke(other, action)])
    const crossed = both('hold')
    await expect.poll(() => both('waiting'), wait).toEqual([1, 1])
    expect(await north()).toMatchObject({ tcp: 1 })
    expect(await south()).toMatchObject({ tcp: 1 })
    await invoke(page, 'cancel')
    await both('release')
    expect(await crossed).toEqual(['AbortError', a.id])
    await expect.poll(north, wait).toMatchObject({ tcp: 0 })
    await expect.poll(south, wait).toMatchObject({ tcp: 0 })

    expect((await runtime(b, 'suspend')).state).toBe('suspended')
    const pending = invoke(page, 'late')
    // Only inspect the host. A visit to South would itself wake the VM.
    await expect.poll(south, wait).toMatchObject({
      state: 'running',
      wakeMs: expect.any(Number),
      tcp: 0,
    })
    expect((await runtime(b, 'stop')).state).toBe('stopped')
    expect(await pending).toBe('disconnected')
    expect(await south()).toMatchObject({ state: 'stopped', tcp: 0 })
    await runtime(b, 'start')
    expect(await invoke(other, 'bind')).toBe(true)
    expect(await invoke(page, 'late')).toBe('1')
  } finally {
    await other.close()
    await close()
  }
})
