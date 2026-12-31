import { expect, test, type APIRequestContext, type Page } from '@playwright/test'
import { join } from 'node:path'
import { agentFixture, call, json, say, type Project } from './agent-fixture'

// Both copies keep the same local socket open, including across receiver restarts.
const sender = `
const inbox = []
socket.on('message', data => inbox.push(data.toString()))
socket.bind(24001, '127.0.0.1')
async function run(action) {
  if (action === 'inbox') return inbox
  await send(action, { address: 'collector.lumi', port: 19000 })
  return socket.address().port
}`

const collector = `
const pending = []
socket.on('message', (data, peer) => pending.push({ value: data.toString(), peer }))
socket.bind(9000, '127.0.0.1')
async function run(action) {
  if (action === 'reverse') {
    writeFileSync('/data/first-peer', JSON.stringify(pending[0].peer))
    const sent = []
    for (const { value, peer } of pending.reverse()) {
      await send(value, peer)
      sent.push(value)
    }
    return sent
  }
  if (action === 'late') {
    await send('late', JSON.parse(readFileSync('/data/first-peer', 'utf8')))
    return true
  }
  return pending.map(packet => packet.value)
}`

function install(script: string, services: object) {
  return `set -e
cat > lumi.json <<'JSON'
${JSON.stringify({ start: 'node server.mjs', ...services })}
JSON
cat > server.mjs <<'JS'
import { createSocket } from 'node:dgram'
import { createServer } from 'node:http'
import { readFileSync, writeFileSync } from 'node:fs'
import { once } from 'node:events'
const socket = createSocket('udp4')
function send(data, peer) {
  return new Promise((resolve, reject) =>
    socket.send(data, peer.port, peer.address, err => err ? reject(err) : resolve()))
}
${script}
await once(socket, 'listening')
createServer(async (req, res) => {
  if (req.method !== 'POST') return res.writeHead(200, { 'Content-Type': 'text/html' }).end('<h1>Peer</h1>')
  res.end(JSON.stringify(await run(req.url.slice(1))))
}).listen(8080, '0.0.0.0')
JS`
}

test('a fork using the same UDP source port gets only its own replies', async ({
  page,
  request,
}) => {
  const { auth, base, dir, owner, turn, command, runtime, restart, close } =
    await agentFixture(page)
  const wait = { timeout: 45000 }
  async function create(title: string, script: string) {
    const project: Project = await json(
      await owner.post(base + '/api/projects', {
        data: { title, description: '', starter: 'blank' },
      }),
    )
    await runtime(project, 'network-off')
    const { last } = await turn(
      project,
      title,
      () => call('bash', { command: script }),
      () => say('Ready.'),
    )
    expect(last.warning).toBeFalsy()
    return project
  }
  async function open(project: Project, tab: Page) {
    await tab.goto(base + '/auth/app/' + project.id, { timeout: 120000 })
    await expect(tab.getByRole('heading')).toHaveText('Peer')
    return (action: string) =>
      tab.evaluate(async (name) => (await fetch('/' + name, { method: 'POST' })).json(), action)
  }
  async function state(user: APIRequestContext, project: Project) {
    const { apps } = await json(await user.get(base + '/api/network'))
    return apps.find((app: Project) => app.id === project.id)
  }

  try {
    await restart()
    await page.goto(base + '/auth/login')
    const receiver = await create(
      'Collector',
      install(collector, {
        exports: { events: { protocol: 'udp', port: 9000 } },
      }),
    )
    const original = await create(
      'Sender',
      install(sender, {
        imports: {
          collector: { protocol: 'udp', port: 19000, service: 'events', project: receiver.id },
        },
      }),
    )
    const fork: Project = (await command(original, 'fork')).project
    expect(fork.id).not.toBe(original.id)
    if ((await runtime(fork, 'status')).network) await runtime(fork, 'network-off')
    const first = await open(original, page)
    const second = await open(fork, await page.context().newPage())
    const receive = await open(receiver, await page.context().newPage())

    // Observe both deliveries before replying. Neither caller retries packets.
    expect(await first('original')).toBe(24001)
    await expect.poll(() => receive('queue'), wait).toEqual(['original'])
    expect(await second('fork')).toBe(24001)
    await expect.poll(() => receive('queue'), wait).toEqual(['original', 'fork'])
    expect(await state(owner, receiver)).toMatchObject({ udp: 2 })
    expect(await receive('reverse')).toEqual(['fork', 'original'])
    await expect.poll(() => first('inbox'), wait).toEqual(['original'])
    await expect.poll(() => second('inbox'), wait).toEqual(['fork'])

    // Replay the saved reply address before a new flow can reuse its ephemeral port.
    await runtime(receiver, 'restart')
    expect(await state(owner, receiver)).toMatchObject({ udp: 0 })
    expect(await receive('late')).toBe(true)
    await first('fresh')
    await expect.poll(() => receive('queue'), wait).toEqual(['fresh'])
    expect(await receive('reverse')).toEqual(['fresh'])
    await expect.poll(() => first('inbox'), wait).toEqual(['original', 'fresh'])
    expect(await second('inbox')).toEqual(['fork'])

    // Transfer only this disposable draft. Alice's fork still knows its ID.
    await runtime(receiver, 'suspend')
    auth.username = 'Bob'
    await request.get(base + '/auth/login')
    const { user } = await json(await request.get(base + '/api/session'))
    expect(user.name).toBe('Bob')
    const { DatabaseSync } = await import('node:sqlite')
    const db = new DatabaseSync(join(dir, 'lumi.sqlite3'))
    try {
      db.prepare('UPDATE project_owners SET user_id=? WHERE project=?').run(user.id, receiver.id)
    } finally {
      db.close()
    }
    expect(await state(request, receiver)).toMatchObject({ state: 'sleeping' })
    expect(await state(owner, fork)).toMatchObject({ error: null })
    await second('forbidden')
    await expect
      .poll(() => state(owner, fork), wait)
      .toMatchObject({
        error: expect.stringContaining('Service unavailable'),
        drops: 1,
      })
    expect(await state(request, receiver)).toMatchObject({ state: 'sleeping', udp: 0 })
  } finally {
    await close()
  }
})
