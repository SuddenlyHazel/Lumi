// Explicit KVM integration test. All VMs belong to a new temporary workspace.
// Pi uses a local Responses fixture. All package installs are offline.
import { test, expect } from '@playwright/test'
import { once } from 'node:events'
import { mkdtemp, rm } from 'node:fs/promises'
import { connect, createServer, type Socket } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { seedDrafts } from './draft-fixture'
import { agentFixture, call, json, say, startHost } from './agent-fixture'

// The two buttons sit on the right where the original chat obscured them.
const index = `<!doctype html><title>Tasks</title>
<script src="/lumi/runtime.js"></script>
<style>button {display:block;margin:16px 0 16px auto}</style>
<h1>Task list</h1><button id="add">Add task</button>
<section hidden><input aria-label="Name"><button id="save">Save task</button></section>
<output></output>
<script>
const form=document.querySelector('section'),out=document.querySelector('output')
document.querySelector('#add').onclick=()=>form.hidden=false
document.querySelector('#save').onclick=async()=>{
  const task=document.querySelector('input').value
  await lumi.storage.set('task',task)
  out.textContent=task
}
lumi.storage.get('task').then(value=>out.textContent=value||'Empty')
</script>`

// A local package exercises npm offline. Once installed, the next boot must
// reuse node_modules and the installation marker from the same virtual disk.
const service = {
  'lumi.json': JSON.stringify({
    start:
      'set -e; if [ ! -e /data/installed ]; then npm install --offline --no-audit --no-fund --no-package-lock; touch /data/installed; fi; exec node server.cjs',
  }),
  'package.json': JSON.stringify({ private: true, dependencies: { marker: 'file:./marker' } }),
  'marker/package.json': JSON.stringify({ name: 'marker', version: '1.0.0' }),
  'marker/index.js': "module.exports='Package ready'",
  'server.cjs': `
const {createServer}=require('node:http')
const {createHash}=require('node:crypto')
const marker=require('marker')
const server=createServer((req,res)=>{
  res.setHeader('Content-Type','text/html')
  res.end('<h1>'+marker+'</h1>')
})
// Send one ordinary WebSocket text frame without pulling a library.
server.on('upgrade',(req,socket)=>{
  const key=req.headers['sec-websocket-key']
  const accept=createHash('sha1').update(key+'258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64')
  socket.write(['HTTP/1.1 101 Switching Protocols','Connection: Upgrade','Upgrade: websocket',
    'Sec-WebSocket-Accept: '+accept,'',''].join('\\r\\n'))
  socket.write(Buffer.from([0x81,2,79,75]))
  socket.on('data',()=>socket.end(Buffer.from([0x88,0])))
})
server.listen(Number(process.env.PORT),'0.0.0.0')
`,
}

// Like an SSH local forward, carry all traffic over one port without changing
// the Host header. Use a different port from the one Lumi sees on the server.
async function forward(base: string) {
  const sockets = new Set<Socket>()
  const server = createServer((browser) => {
    const host = connect(Number(new URL(base).port), '127.0.0.1')
    for (const socket of [browser, host]) {
      sockets.add(socket)
      socket.on('error', () => socket.destroy())
      socket.on('close', () => {
        sockets.delete(socket)
        browser.destroy()
        host.destroy()
      })
    }
    browser.pipe(host).pipe(browser)
  })
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  const address = server.address()
  if (!address || typeof address === 'string') throw Error('Missing local port')
  return {
    base: 'http://127.0.0.1:' + address.port,
    close() {
      server.close()
      for (const socket of sockets) socket.destroy()
    },
  }
}

test('persistent project VMs, private origins, restore and restart', async ({ page, request }) => {
  test.skip(process.env.LUMI_KVM_TEST !== '1', 'Requires the bundled Linux guest and KVM')
  test.setTimeout(660000)
  const dir = await mkdtemp(join(tmpdir(), 'lp-'))
  let host: Awaited<ReturnType<typeof startHost>> | undefined
  let tunnel: Awaited<ReturnType<typeof forward>> | undefined
  const url = (id: string) => (tunnel ?? host)!.base + '/api/projects/' + id
  async function runtime(id: string, action?: string) {
    const path = url(id) + '/runtime'
    const response = action
      ? await request.post(path, { data: { action }, timeout: 75000 })
      : await request.get(path, {
          timeout: 120000,
          headers: { 'Content-Type': 'application/json' },
        })
    const state = await json(response)
    if (state.error) throw Error(state.error)
    return state
  }
  try {
    const [tasks, backend] = await seedDrafts(dir, request, [
      {
        title: 'Persistent tasks',
        versions: [
          { 'index.html': index.replace('Task list', 'Earlier tasks') },
          { 'index.html': index },
        ],
      },
      {
        title: 'Local backend',
        versions: [{ 'lumi.json': JSON.stringify({ start: 'exit 1' }) }, service],
      },
    ])
    host = await startHost(dir, { idleSeconds: 8 })
    expect((await json(await request.get(host.base + '/api/status'))).agent.ready).toBe(false)
    const versions = await json(await request.get(url(tasks) + '/versions'))
    expect(versions.map((v: { version: number }) => v.version)).toEqual([2, 1])
    await host.shutdown()
    host = await startHost(dir, { idleSeconds: 8 })
    tunnel = await forward(host.base)
    const localPort = new URL(tunnel.base).port
    expect(localPort).not.toBe(new URL(host.base).port)
    const first = await runtime(tasks, 'start')
    expect(first.state).toBe('active')
    expect(await json(await request.get(url(tasks) + '/versions'))).toEqual(versions)
    expect(new URL(first.url).hostname).toBe(tasks + '.localhost')
    expect(new URL(first.url).port).toBe(localPort)
    await runtime(tasks, 'always-on')
    await page.setViewportSize({ width: 1280, height: 720 })
    await page.goto(tunnel.base)
    await page.getByRole('button', { name: /Persistent tasks/ }).click()
    await page.getByRole('button', { name: 'Open builder' }).click()
    const app = page.frameLocator('iframe[title="App preview"]')
    await expect(app.locator('output')).toHaveText('Empty', { timeout: 30000 })
    await expect(page.getByText('Saved conversation')).toBeVisible()
    await app.getByText('Add task').click()
    await app.getByLabel('Name').fill('Buy tea')
    await app.getByText('Save task').click()
    await expect(app.locator('output')).toHaveText('Buy tea')
    const opened = page.waitForEvent('popup')
    await page.getByRole('link', { name: 'Open app in new tab' }).click()
    const tab = await opened
    await expect(tab.locator('output')).toHaveText('Buy tea')
    expect(await tab.evaluate(() => window.opener)).toBeNull()
    expect(await tab.evaluate(async () => (await fetch('/lumi/auth/me')).json())).toMatchObject({
      authenticated: false,
      id: 'local',
    })
    await tab.close()
    await app.getByLabel('Name').fill('Buy coffee')
    await page.getByRole('button', { name: 'Hide chat' }).click()
    await expect(app.getByLabel('Name')).toHaveValue('Buy coffee')
    await page.setViewportSize({ width: 390, height: 844 })
    await expect(page.locator('body')).toHaveJSProperty('scrollWidth', 390)
    await app.getByText('Save task').click()
    await expect(app.locator('output')).toHaveText('Buy coffee')
    await page.goto(first.url)
    await expect(page.locator('output')).toHaveText('Buy coffee')
    await page.evaluate(async () => {
      localStorage.setItem('project', 'tasks')
      const res = await fetch('/lumi/files?key=receipt', { method: 'PUT', body: 'Coffee' })
      if (!res.ok) throw Error('Could not store attachment')
    })
    await page.goto('about:blank')

    const second = await runtime(backend, 'start')
    expect(new URL(second.url).hostname).toBe(backend + '.localhost')
    expect(new URL(second.url).port).toBe(localPort)
    await runtime(backend, 'always-on')
    await page.goto(second.url)
    await expect(page.locator('h1')).toHaveText('Package ready')
    expect(await page.evaluate(() => localStorage.getItem('project'))).toBeNull()
    expect(
      await page.evaluate(
        () =>
          new Promise<string>((resolve, reject) => {
            const ws = new WebSocket('ws://' + location.host + '/echo')
            const timeout = setTimeout(() => reject(Error('No WebSocket message')), 10000)
            ws.onmessage = (event) => {
              clearTimeout(timeout)
              resolve(event.data)
              ws.close()
            }
            ws.onerror = () => reject(Error('WebSocket failed'))
          }),
      ),
    ).toBe('OK')
    await page.goto('about:blank')
    await runtime(tasks, 'auto')
    await expect
      .poll(async () => (await runtime(tasks)).state, { timeout: 120000, intervals: [1000] })
      .toBe('suspended')
    const awake = await runtime(backend)
    expect(awake.alwaysOn).toBe(true)
    expect(['active', 'idle']).toContain(awake.state)
    await page.goto(first.url, { timeout: 60000 })
    await expect(page.locator('output')).toHaveText('Buy coffee')
    expect((await runtime(tasks)).state).toBe('active')
    await page.goto('about:blank')
    expect((await runtime(tasks, 'stop')).state).toBe('stopped')
    expect((await runtime(tasks, 'start')).url).toBe(first.url)

    const list = await json(await request.get(tunnel.base + '/api/projects'))
    const revision = list.find((p: { id: string }) => p.id === tasks).revision
    expect(revision).toBe(3)
    const diff = await json(await request.get(url(tasks) + '/versions/2'))
    expect(diff.diff).toContain('Earlier tasks')
    const restored = await json(
      await request.post(url(tasks) + '/versions/1/restore', { data: { revision } }),
    )
    expect(restored.app.version).toBe(3)
    expect(restored.app.commit).toMatch(/^[a-f0-9]{40}$/)
    await page.goto(first.url)
    await expect(page.getByRole('heading')).toHaveText('Earlier tasks')
    await expect(page.locator('output')).toHaveText('Buy coffee')
    await page.goto('about:blank')
    await host.shutdown()
    host = await startHost(dir, { idleSeconds: 8 })
    await expect
      .poll(async () => (await runtime(backend)).state, { timeout: 60000 })
      .toMatch(/^(active|idle)$/)
    expect((await runtime(backend, 'restart')).url).toBe(second.url)
    await page.goto(second.url)
    await expect(page.locator('h1')).toHaveText('Package ready')
    const oldApp = await json(await request.get(url(backend) + '/app'))
    expect(oldApp.version).toBe(2)
    // A startup failure must leave the last good commit and server recoverable.
    const current = await json(await request.get(tunnel.base + '/api/projects'))
    const failed = await request.post(url(backend) + '/versions/1/restore', {
      data: { revision: current.find((p: { id: string }) => p.id === backend).revision },
      timeout: 75000,
    })
    expect(failed.status()).toBe(409)
    expect(await json(await request.get(url(backend) + '/app'))).toEqual(oldApp)
    expect((await runtime(backend, 'start')).url).toBe(second.url)
    await page.reload()
    await expect(page.locator('h1')).toHaveText('Package ready')
    expect((await runtime(tasks, 'start')).url).toBe(first.url)
    await page.goto(first.url)
    await expect(page.getByRole('heading')).toHaveText('Earlier tasks')
    await expect(page.locator('output')).toHaveText('Buy coffee')
    expect(await page.evaluate(() => localStorage.getItem('project'))).toBe('tasks')
    expect(await page.evaluate(async () => (await fetch('/lumi/files?key=receipt')).text())).toBe(
      'Coffee',
    )
  } finally {
    await page.close().catch(() => {})
    tunnel?.close()
    await host?.shutdown()
    await rm(dir, { recursive: true, force: true })
  }
})

test('a signed-in project loads its own identity in a preview and a separate tab', async ({
  page,
  request,
}) => {
  const { auth, base, turn, restart, close } = await agentFixture(page)
  try {
    await restart()
    await page.goto(base + '/auth/login')
    const project = await json(
      await page.request.post(base + '/api/projects', {
        data: { title: 'Private tasks', description: 'Who am I?', starter: 'blank' },
      }),
    )
    const html =
      '<!doctype html><script src="/lumi/runtime.js"></script><p>Loading</p><script>lumi.auth.me().then(user=>document.querySelector("p").textContent=user.name+" "+user.id)</script>'
    await turn(
      project,
      'Show my identity',
      () => call('write', { path: 'index.html', content: html }),
      () => say('Ready.'),
    )
    const url = 'http://' + project.id + '.localhost:' + auth.port + '/'
    expect((await request.get(url)).status()).toBe(401)
    await page.reload()
    await page.getByRole('button', { name: /Private tasks/ }).click()
    const app = page.frameLocator('iframe[title="App preview"]')
    await expect(app.locator('p')).toHaveText(/^Alice [a-f0-9]{64}$/, { timeout: 90000 })
    const identity = await app.locator('p').textContent()
    const opened = page.waitForEvent('popup')
    await page.getByRole('link', { name: 'Open app in new tab' }).click()
    const tab = await opened
    await expect(tab.locator('p')).toHaveText(identity!)
    expect(tab.url()).toBe(url)
    await tab.reload()
    await expect(tab.locator('p')).toHaveText(identity!)
    await page.request.post(base + '/auth/logout', { headers: { Origin: base } })
    expect(await tab.evaluate(async () => (await fetch('/lumi/auth/me')).status)).toBe(401)
    // A bookmarked app starts a new login and reopens the same private app.
    await tab.goto(url)
    await expect(tab.locator('p')).toHaveText(identity!)
    expect(tab.url()).toBe(url)
    await tab.close()
  } finally {
    await page.close().catch(() => {})
    await close()
  }
})
