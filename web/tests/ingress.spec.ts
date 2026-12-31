import { expect, test } from '@playwright/test'
import { createSocket, type Socket } from 'node:dgram'
import { once } from 'node:events'
import { writeFile } from 'node:fs/promises'
import { createConnection, createServer } from 'node:net'
import { join } from 'node:path'
import { agentFixture, call, json, say, type Project } from './agent-fixture'

// Set this only on an isolated test network to exercise the virtio-net path.
const host = process.env.LUMI_TEST_INGRESS_IP ?? '127.42.0.2'
const source = host.startsWith('127.') ? '127.0.0.1' : host

function install(version: number, port = 18000 + version) {
  return `set -e
cat > lumi.json <<'JSON'
${JSON.stringify({
  start: 'node app.mjs',
  exports: {
    database: { protocol: 'tcp', port },
    music: { protocol: 'udp', port },
    ...(version === 2 ? { extra: { protocol: 'tcp', port: 18600 } } : {}),
  },
})}
JSON
cat > app.mjs <<'JS'
import { createServer } from 'node:http'
import { createServer as tcp } from 'node:net'
import { createSocket } from 'node:dgram'
createServer((req,res) => res.end('Ready')).listen(8080, '0.0.0.0')
setTimeout(() => {
  tcp({ allowHalfOpen: true }, socket => {
    socket.write('hello${version} ' + socket.remoteAddress + ':' + socket.remotePort)
    let request = ''
    socket.on('data', data => request += data)
    socket.on('end', () => socket.end(request))
    socket.on('error', () => {})
  }).listen(${port}, '0.0.0.0')
  const udp = createSocket('udp4')
  udp.on('message', (data, peer) => {
    const reply = data.equals(Buffer.from('peer?')) ? peer.address + ':' + peer.port : data
    udp.send(reply, peer.port, peer.address)
  })
  udp.bind(${port}, '0.0.0.0')
}, 400)
JS`
}

async function reserve(port = 0) {
  const server = createServer()
  server.listen(port, host)
  await once(server, 'listening')
  const address = server.address()
  if (!address || typeof address === 'string') throw Error('Missing listener')
  return { port: address.port, close: () => server.close() }
}

async function tcp(port: number, version: number) {
  const socket = createConnection({ port, host })
  socket.setTimeout(75000, () => socket.destroy(Error('Timeout waiting for server')))
  try {
    await once(socket, 'connect')
    const greeting = 'hello' + version + ' ' + socket.localAddress + ':' + socket.localPort
    let result = ''
    for await (const chunk of socket) {
      result += chunk
      if (!socket.writableEnded && result.length >= greeting.length) {
        expect(result).toBe(greeting)
        socket.end('request')
      }
    }
    expect(result).toBe(greeting + 'request')
  } finally {
    socket.destroy()
  }
}

async function udp(socket: Socket, port: number, data: Buffer) {
  const response = once(socket, 'message', { signal: AbortSignal.timeout(75000) })
  socket.send(data, port, host)
  const [packet, peer] = await response
  if (data.equals(Buffer.from('peer?'))) {
    expect(packet.toString()).toBe(source + ':' + socket.address().port)
  } else {
    expect(packet.equals(data)).toBe(true)
  }
  expect(peer).toMatchObject({ address: host, port })
}

test('host forwards follow only the published exports and wake the VM for raw TCP and UDP', async ({
  page,
}) => {
  const { auth, dir, base, owner, turn, command, runtime, restart, close, path, data } =
    await agentFixture(page)
  const first = createSocket('udp4')
  const second = createSocket('udp4')
  const blocked = await reserve()
  const extra = await reserve()
  const { port } = blocked
  try {
    async function login(idleSeconds = 0) {
      await restart(idleSeconds)
      await page.goto(base + '/auth/login')
    }
    await login()
    const project: Project = await json(
      await owner.post(base + '/api/projects', {
        data: { title: 'Synth', description: '', starter: 'blank' },
      }),
    )
    const mappings = [
      { project: project.id, service: 'database', protocol: 'tcp', listen: host + ':' + port },
      { project: project.id, service: 'music', protocol: 'udp', listen: host + ':' + port },
      { project: project.id, service: 'extra', protocol: 'tcp', listen: host + ':' + extra.port },
    ]
    const file = join(dir, 'forwards.json')
    await writeFile(file, JSON.stringify(mappings))
    Object.assign(auth.env, { LUMI_FORWARDS_FILE: file })
    await login()
    await runtime(project, 'network-off')
    async function update(version: number) {
      const { last } = await turn(
        project,
        'Install ' + version,
        () => call('bash', { command: install(version) }),
        () => say('Ready.'),
      )
      expect(last.warning).toBeFalsy()
    }
    async function conflict(expected: number) {
      const result = await owner.post(path(project) + '/publish', {
        data: data(project),
        timeout: 120000,
      })
      expect(result.status()).toBe(409)
      expect(await result.text()).toContain('TCP port ' + expected)
    }
    async function state() {
      const { apps } = await json(await owner.get(base + '/api/network'))
      return apps.find((app: Project) => app.id !== project.id)
    }
    await update(1)
    expect(await json(await owner.get(path(project) + '/forwards'))).toEqual(mappings.slice(0, 2))
    await conflict(port)
    expect(await state()).toBeUndefined()
    blocked.close()
    await command(project, 'publish')
    await login(2)
    expect(await state()).toMatchObject({ state: 'sleeping', listening: true, tcp: 0, udp: 0 })
    let start = Date.now()
    await tcp(port, 1)
    console.log('First TCP exchange (ms)', Date.now() - start)
    expect(await state()).toMatchObject({ state: 'running', listening: true })
    // Leave Lumi up. The socket must survive automatic suspension of this VM.
    await expect
      .poll(state, { timeout: 75000 })
      .toMatchObject({ state: 'sleeping', listening: true })
    start = Date.now()
    await udp(first, port, Buffer.from('peer?'))
    console.log('UDP reply after idle suspension (ms)', Date.now() - start)
    expect(await state()).toMatchObject({ state: 'running', udp: 1 })
    await login()
    expect(await state()).toMatchObject({ state: 'sleeping', listening: true })
    start = Date.now()
    await Promise.all([
      udp(first, port, Buffer.from([0, 1, 255])),
      udp(second, port, Buffer.from('other')),
    ])
    console.log('First UDP replies (ms)', Date.now() - start)
    await Promise.all([first, second].map((socket) => udp(socket, port, Buffer.from('peer?'))))
    await udp(first, port, Buffer.alloc(0))
    await udp(second, port, Buffer.alloc(65507, 123))
    expect(await state()).toMatchObject({ state: 'running', udp: 2, drops: 0 })
    await update(2)
    await conflict(extra.port)
    await tcp(port, 1)
    extra.close()
    await command(project, 'publish')
    await tcp(port, 2)
    await udp(first, port, Buffer.from('new'))

    // A conflict on restart leaves the studio usable and the whole set closed.
    // Republish after fixing the conflict, without sending traffic to clear errors.
    const conflictOnBoot = await reserve()
    try {
      await writeFile(
        file,
        JSON.stringify([...mappings, { ...mappings[0], listen: host + ':' + conflictOnBoot.port }]),
      )
      await login()
      expect(await state()).toMatchObject({
        state: 'sleeping',
        listening: false,
        error: expect.stringContaining('Could not reopen'),
      })
      const closed = await reserve(port)
      closed.close()
    } finally {
      conflictOnBoot.close()
    }
    await command(project, 'publish')
    expect(await state()).toMatchObject({ listening: true, error: null })
    await tcp(port, 2)
    await command(project, 'unpublish')
    expect(await state()).toMatchObject({ state: 'unpublished', listening: false })
    const free = await reserve(port)
    free.close()
    const released = createSocket('udp4')
    released.bind(port, host)
    await once(released, 'listening')
    released.close()
  } finally {
    first.close()
    second.close()
    blocked.close()
    extra.close()
    await close()
  }
})

test('Pi requests ports through MCP and only an operator can forward the saved exports', async ({
  page,
  request,
}) => {
  const { auth, base, owner, turn, command, runtime, restart, close, path } =
    await agentFixture(page)
  const reservation = await reserve()
  const { port } = reservation
  const listen = host + ':' + port
  const socket = createSocket('udp4')
  async function signIn() {
    await restart()
    auth.username = 'Bob'
    await request.get(base + '/auth/login')
    auth.username = 'Alice'
    await page.goto(base + '/auth/login')
  }
  const network = (user = owner) => user.get(base + '/api/network').then(json)
  const endpoint = (id: number) => base + '/api/network/requests/' + id
  const approve = { action: 'approve', listen, expected: 'pending' }
  try {
    await signIn()
    const { user } = await json(await request.get(base + '/api/session'))
    Object.assign(auth.env, { LUMI_NETWORK_OPERATORS: user.id })
    await signIn()
    const project: Project = await json(
      await owner.post(base + '/api/projects', {
        data: { title: 'Instruments', description: '', starter: 'blank' },
      }),
    )
    await runtime(project, 'network-off')
    const database = {
      service: 'database',
      protocol: 'tcp',
      port: 18001,
      reason: 'Connect a desktop client.',
    }
    const music = {
      service: 'music',
      protocol: 'udp',
      port: 18001,
      reason: 'Receive controller packets.',
    }
    const { last } = await turn(
      project,
      'Connect these devices',
      () => call('bash', { command: install(1) }),
      () => call('request_port', database),
      (input) => {
        expect(input).toContain('staged')
        return call('request_port', music)
      },
      () => call('request_port', music),
      () => say('Requested the ports.'),
    )
    expect(last.warning).toBeFalsy()
    expect(last.app.history.at(-1).portRequests).toEqual([database, music])
    await page.goto(base)
    await page.getByRole('button', { name: /Instruments/ }).click()
    const cards = page.getByRole('button', { name: 'View in Network' })
    await expect(cards).toHaveCount(2)
    await cards.first().click()
    const review = page.getByRole('dialog', { name: 'Network' })
    await expect(review).toContainText(database.reason)
    await expect(review.getByRole('button', { name: 'Deny' })).toHaveCount(0)
    await review.getByRole('button', { name: 'Close' }).click()
    await page.goto(base)
    const queue = await network()
    expect(queue.operator).toBe(false)
    expect(queue.requests).toHaveLength(2)
    const [second, first] = queue.requests
    expect(first).toMatchObject({ ...database, status: 'pending', draft: true, published: false })
    expect((await owner.post(endpoint(first.id), { data: approve })).status()).toBe(403)
    const operator = await network(request)
    expect(operator.operator).toBe(true)
    expect(operator.apps).toHaveLength(0)
    expect(operator.requests).toHaveLength(2)
    expect(
      (
        await request.post(endpoint(first.id), { data: { ...approve, listen: '0.0.0.0:9000' } })
      ).status(),
    ).toBe(400)
    reservation.close()
    await json(await request.post(endpoint(first.id), { data: approve }))
    const free = await reserve(port)
    free.close()
    expect(await json(await owner.get(path(project) + '/forwards'))).toEqual([
      { project: project.id, service: 'database', protocol: 'tcp', listen },
    ])
    await command(project, 'publish')
    await tcp(port, 1)
    const occupied = createSocket('udp4')
    try {
      occupied.bind(port, host)
      await once(occupied, 'listening')
      expect((await request.post(endpoint(second.id), { data: approve })).status()).toBe(409)
      await tcp(port, 1)
    } finally {
      occupied.close()
    }
    await json(await request.post(endpoint(second.id), { data: { action: 'deny' } }))
    expect((await network()).requests[0].status).toBe('denied')
    expect((await request.post(endpoint(second.id), { data: approve })).status()).toBe(409)
    await json(
      await request.post(endpoint(second.id), { data: { ...approve, expected: 'denied' } }),
    )
    await udp(socket, port, Buffer.from('live'))
    expect((await request.post(endpoint(second.id), { data: approve })).status()).toBe(409)
    await signIn()
    const restored = await network()
    expect(restored.requests.every((r: { listening: boolean }) => r.listening)).toBe(true)
    expect(restored.apps.find((a: { published: boolean }) => a.published).state).toBe('sleeping')
    await udp(socket, port, Buffer.from('resume'))
    await tcp(port, 1)
    await json(await request.post(endpoint(first.id), { data: { action: 'revoke' } }))
    const released = await reserve(port)
    released.close()
    await udp(socket, port, Buffer.from('still active'))
    await turn(
      project,
      'Which ports are available?',
      () => call('list_port_requests', {}),
      (input) => {
        expect(input).toContain('revoked')
        expect(input).toContain('approved')
        return call('request_port', database)
      },
      (input) => {
        expect(input).toContain('revoked')
        return say('Checked.')
      },
    )
    expect((await network()).requests).toHaveLength(2)
    await command(project, 'unpublish')
    expect((await network()).requests.every((r: { listening: boolean }) => !r.listening)).toBe(true)
  } finally {
    socket.close()
    reservation.close()
    await close()
  }
})

test('auto accept applies to new Pi requests before and after publication and survives restart', async ({
  page,
  request,
}) => {
  const { auth, base, owner, turn, command, runtime, restart, close } = await agentFixture(page)
  const socket = createSocket('udp4')
  const reservation = await reserve()
  const port = reservation.port === 40587 ? 18001 : reservation.port
  const listen = host + ':' + port
  const network = (user = owner) => user.get(base + '/api/network').then(json)
  const policy = base + '/api/network/policy'
  const enable = { revision: 0, autoAccept: host }
  const signIn = async () => {
    await restart()
    auth.username = 'Bob'
    await request.get(base + '/auth/login')
    auth.username = 'Alice'
    await page.goto(base + '/auth/login')
  }
  try {
    await signIn()
    const { user } = await json(await request.get(base + '/api/session'))
    Object.assign(auth.env, { LUMI_NETWORK_OPERATORS: user.id })
    await signIn()
    expect((await network(request)).portPolicy).toEqual({ revision: 0, autoAccept: null })
    expect((await owner.put(policy, { data: enable })).status()).toBe(403)
    expect(
      (await request.put(policy, { data: { ...enable, autoAccept: '0.0.0.0' } })).status(),
    ).toBe(400)
    expect(await json(await request.put(policy, { data: enable }))).toEqual({
      ...enable,
      revision: 1,
    })
    expect((await request.put(policy, { data: enable })).status()).toBe(409)
    expect((await network()).portPolicy).toBeNull()
    const project: Project = await json(
      await owner.post(base + '/api/projects', {
        data: { title: 'Devices', description: '', starter: 'blank' },
      }),
    )
    await runtime(project, 'network-off')
    const database = { service: 'database', protocol: 'tcp', port, reason: 'Desktop access.' }
    const music = { service: 'music', protocol: 'udp', port, reason: 'Keyboard input.' }
    reservation.close()
    await turn(
      project,
      'Set up devices and request the database port',
      () => call('bash', { command: install(1, port) }),
      () => call('request_port', database),
      () => say('Requested.'),
    )
    const [first] = (await network()).requests
    expect(first).toMatchObject({
      status: 'approved',
      automatic: 'accepted',
      listen,
      listening: false,
    })
    const free = await reserve(port)
    free.close()
    await command(project, 'publish')
    await tcp(port, 1)
    await turn(
      project,
      'Connect the keyboard',
      () => call('request_port', music),
      () => say('Requested.'),
    )
    expect((await network()).requests[0]).toMatchObject({
      status: 'approved',
      automatic: 'accepted',
      listen,
      listening: true,
    })
    await udp(socket, port, Buffer.from('keyboard'))
    await signIn()
    expect((await network(request)).portPolicy).toEqual({ ...enable, revision: 1 })
    expect((await network()).apps.find((a: { published: boolean }) => a.published).state).toBe(
      'sleeping',
    )
    await udp(socket, port, Buffer.from('wake'))
    await tcp(port, 1)
    await json(
      await request.post(base + '/api/network/requests/' + first.id, {
        data: { action: 'revoke' },
      }),
    )
    await turn(
      project,
      'Try again',
      () => call('request_port', database),
      (input) => {
        expect(input).toContain('revoked')
        return say('Revoked.')
      },
    )
    const released = await reserve(port)
    released.close()
    await json(await request.put(policy, { data: { revision: 1, autoAccept: null } }))
    expect((await network()).autoAccept).toBe(false)
    await udp(socket, port, Buffer.from('existing'))
    await command(project, 'unpublish')
  } finally {
    socket.close()
    reservation.close()
    await close()
  }
})
