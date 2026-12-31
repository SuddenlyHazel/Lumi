// Two real VMs in a disposable local workspace. Only loopback model responses and test credentials.
import { expect, test } from '@playwright/test'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdtemp, rm } from 'node:fs/promises'
import { get } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { json } from './agent-fixture'
import { binary } from './workspace'
import { seedDrafts } from './draft-fixture'

const workerSource = `
import { randomUUID } from 'node:crypto'
import { createServer } from 'node:http'
import { appendFileSync, existsSync, readFileSync } from 'node:fs'
import { setTimeout as sleep } from 'node:timers/promises'

const boot = randomUUID()
const count = file => existsSync(file) ? readFileSync(file).length : 0
createServer(async (req, res) => {
  if (req.url === '/submit') {
    res.flushHeaders()
    await sleep(55000)
    appendFileSync('/data/finished', 'x')
  }
  res.end(JSON.stringify(count('/data/finished')))
}).listen(9000, '127.0.0.1')
createServer((req, res) => {
  if (req.url === '/exit') {
    res.end('bye', () => process.exit(1))
    return
  }
  if (req.url === '/write' && req.method === 'POST') {
    appendFileSync('/data/writes', 'x')
    process.exit(1) // Commit, then lose the response.
  }
  if (req.url === '/events') {
    res.writeHead(200, { 'content-type': 'text/event-stream' })
    const timer = setInterval(() => res.write('data: live\\n\\n'), 200)
    res.on('close', () => clearInterval(timer))
    return
  }
  res.end(JSON.stringify({boot, writes: count('/data/writes')}))
}).listen(8080, '0.0.0.0')
`

const callerSource = `
import { createServer, get } from 'node:http'
import { appendFileSync, existsSync, readFileSync } from 'node:fs'
createServer((req, res) => {
  const submit = req.url === '/submit'
  get('http://worker.lumi:19000/' + (submit ? 'submit' : 'count'), { agent: false }, upstream => {
    // Release the browser lease. Only the private TCP connection keeps the two VMs awake.
    if (submit) res.writeHead(202).end()
    let body = ''
    upstream.on('data', chunk => { body += chunk })
    upstream.on('end', () => {
      if (submit) appendFileSync('/data/replies', body)
      else res.end(JSON.stringify({
        finished: Number(body),
        replies: existsSync('/data/replies') ? readFileSync('/data/replies', 'utf8') : '',
      }))
    })
  }).on('error', () => res.writeHead(503).end())
}).listen(8080, '0.0.0.0')
`

test('VM work survives idle time, key rotation, disconnects and server exit, then drains on shutdown', async ({
  request,
}) => {
  test.skip(process.env.LUMI_KVM_TEST !== '1', 'Requires the bundled Linux guest and KVM')
  test.setTimeout(600000)
  const dir = await mkdtemp(join(tmpdir(), 'lc-'))
  const backend = (title: string, source: string, services: object) => ({
    title,
    versions: [
      {
        'lumi.json': JSON.stringify({ start: 'node server.mjs', ...services }),
        'server.mjs': source,
      },
    ],
  })
  const jobs = { protocol: 'tcp', port: 9000 }
  async function seed() {
    const [worker] = await seedDrafts(dir, request, [
      backend('Worker', workerSource, { exports: { jobs } }),
    ])
    const [caller] = await seedDrafts(dir, request, [
      backend('Caller', callerSource, {
        imports: { worker: { project: worker, service: 'jobs', protocol: 'tcp', port: 19000 } },
      }),
    ])
    return { worker, caller }
  }
  const { worker, caller } = await seed().catch(async (error) => {
    await rm(dir, { recursive: true, force: true })
    throw error
  })
  const host = spawn(binary, ['serve', '--port', '0', '--data-dir', dir], {
    cwd: dir,
    env: { PATH: process.env.PATH, HOME: dir, OPENAI_API_KEY: '', LUMI_IDLE_SECONDS: '8' },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  const exited = once(host, 'exit')
  const logs: string[] = []
  createInterface({ input: host.stderr }).on('line', (line) => logs.push(line))
  async function shutdown() {
    host.kill('SIGTERM')
    const timer = setTimeout(() => host.kill('SIGKILL'), 45000)
    try {
      const [code, signal] = await exited
      expect(signal).toBeNull()
      expect(code).toBe(0)
    } finally {
      clearTimeout(timer)
    }
  }

  try {
    const [ready] = await Promise.race([
      once(createInterface({ input: host.stdout }), 'line'),
      exited.then(() => {
        throw Error('Temporary workspace exited during startup')
      }),
    ])
    const base = String(ready).match(/http:\/\/127\.0\.0\.1:\d+/)?.[0]
    if (!base) throw Error('Temporary workspace did not start')
    const timeout = 120000
    const wait = { timeout, intervals: [500] }
    const headers = (id: string) => ({ Host: id + '.localhost:' + new URL(base).port })
    const send = (path: string) => request.post(base + path, { headers: headers(worker), timeout })
    async function runtime(id: string, action?: string) {
      const url = base + '/api/projects/' + id + '/runtime'
      return json(
        action
          ? await request.post(url, { data: { action }, timeout })
          : await request.get(url, { timeout }),
      )
    }
    async function network() {
      const { apps } = await json(await request.get(base + '/api/network'))
      return {
        worker: apps.find((app: { id: string }) => app.id === worker),
        caller: apps.find((app: { id: string }) => app.id === caller),
      }
    }
    const activity = async () => (await network()).worker
    const connection = await json(
      await request.post(base + '/api/connections', {
        data: {
          projectId: worker,
          name: 'TEST_TOKEN',
          host: 'api.example.org',
          secret: 'fixture-key',
        },
      }),
    )
    const rotate = (secret: string) =>
      request.put(base + '/api/connections/' + connection.id, { data: { secret }, timeout })
    await runtime(caller, 'network-off')
    await runtime(worker, 'network-off')

    await test.step('a slow private response keeps both VMs awake past the idle deadline', async () => {
      const submit = await request.post(base + '/submit', { headers: headers(caller), timeout })
      expect(submit.status()).toBe(202)
      // Inspect only the host. Touching either guest would reset its idle timer.
      await expect.poll(network, wait).toMatchObject({
        worker: { state: 'running', tcp: 1, exports: { jobs } },
        caller: { state: 'running' },
      })
      await expect.poll(network, wait).toMatchObject({
        worker: { state: 'sleeping', tcp: 0 },
        caller: { state: 'sleeping' },
      })
    })

    await test.step('rotating a key preserves sleep eligibility and respects explicit Stop', async () => {
      const sleeping = { state: 'sleeping', exports: { jobs } }
      expect(await activity()).toMatchObject(sleeping)
      const { DatabaseSync } = await import('node:sqlite')
      const db = new DatabaseSync(join(dir, 'lumi.sqlite3'))
      try {
        db.exec(
          "CREATE TRIGGER reject_rotation BEFORE UPDATE ON connections BEGIN SELECT RAISE(ABORT, 'fixture'); END",
        )
        expect((await rotate('rejected')).status()).toBe(500)
        expect(await activity()).toMatchObject(sleeping)
        db.exec('DROP TRIGGER reject_rotation')
      } finally {
        db.close()
      }
      await json(await rotate('replacement'))
      expect(await activity()).toMatchObject(sleeping)
      await runtime(caller, 'network-off')
      // A read of the sleeping worker must serialize with the caller's TCP wake.
      const [version, count] = await Promise.all([
        request.get(base + '/api/projects/' + worker + '/versions/1', { timeout }).then(json),
        request.get(base + '/', { headers: headers(caller), timeout }).then(json),
      ])
      expect(version.diff).toContain('jobs')
      expect(count).toEqual({ finished: 1, replies: '1' })
      await runtime(worker, 'stop')
      await json(await rotate('while-stopped'))
      const denied = await request.get(base + '/', { headers: headers(caller), timeout })
      expect(denied.status()).toBe(503)
      expect(await activity()).toMatchObject({ state: 'stopped', tcp: 0 })
      await runtime(caller, 'stop')
    })

    await test.step('closing the first request cannot abandon a cold boot', async () => {
      const start = logs.length
      const bootCount = () =>
        logs
          .slice(start)
          .filter((line) => line.includes('Waking project VM') && line.includes(worker)).length
      const visit = get(base + '/', { headers: headers(worker), agent: false })
      visit.on('error', () => {}) // Intentional cancellation.
      try {
        await expect.poll(bootCount, { intervals: [20], timeout: 10000 }).toBe(1)
      } finally {
        visit.destroy()
      }
      // A status request never opens the app. The initial boot must complete on its own.
      await expect.poll(async () => (await runtime(worker)).state, wait).toMatch(/^(active|idle)$/)
      expect(bootCount()).toBe(1)
    })

    await test.step('recheck crashed backends without replaying a write', async () => {
      const current = () => request.get(base + '/', { headers: headers(worker), timeout })
      const before = await json(await current())
      expect(await (await send('/exit')).text()).toBe('bye')
      async function recover(previous: string) {
        // Permit a first failed connection. Keep visiting sooner than idle suspension.
        const first = await current()
        expect([200, 502, 503]).toContain(first.status())
        const app = await json(first.ok() ? first : await current())
        expect(app.boot).not.toBe(previous)
        return app
      }
      const restarted = await recover(before.boot)
      expect((await send('/write')).status()).toBe(502)
      expect((await recover(restarted.boot)).writes).toBe(1)
    })

    await test.step('shutdown completes with an open event stream', async () => {
      const stream = get(base + '/events', { headers: headers(worker), agent: false })
      try {
        const [res] = await once(stream, 'response')
        expect(res.statusCode).toBe(200)
        const [chunk] = await once(res, 'data')
        expect(chunk.toString()).toContain('data: live')
        await shutdown()
      } finally {
        stream.destroy()
      }
    })
  } catch (err) {
    console.error(logs.slice(-20).join('\n'))
    throw err
  } finally {
    if (host.exitCode === null && host.signalCode === null) await shutdown()
    await rm(dir, { recursive: true, force: true })
  }
})
