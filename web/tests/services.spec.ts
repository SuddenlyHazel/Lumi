import { expect, test } from '@playwright/test'
import { once } from 'node:events'
import { writeFile } from 'node:fs/promises'
import { createServer } from 'node:net'
import { join } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { gzipSync } from 'node:zlib'
import { connectAsync } from 'mqtt'
import { rolldown } from 'rolldown'
import { agentFixture, call, json, say, type Project } from './agent-fixture'

// Bundle pinned development dependencies on the host. Neither VM needs internet access.
async function install() {
  const build = await rolldown({ input: 'tests/fixtures/broker.mjs', platform: 'node' })
  try {
    const { output } = await build.generate({ format: 'esm', minify: true })
    expect(output).toHaveLength(1)
    const encoded = gzipSync(output[0].code).toString('base64')
    const spec = {
      jobs: [{ name: 'broker', command: 'node broker.mjs', restart: 'always', tcpExport: 'mqtt' }],
      exports: { mqtt: { protocol: 'tcp', port: 1883 } },
    }
    return [
      'set -e',
      "echo '<h1>Meter</h1>' > index.html",
      "echo '" + JSON.stringify(spec) + "' > lumi.json",
      "echo '" + encoded + "' | base64 -d | gzip -d > broker.mjs",
    ].join('\n')
  } finally {
    await build.close()
  }
}

test('an MQTT job recovers independently and an always-on release survives updates', async ({
  page,
  browser,
}) => {
  const { dir, auth, base, owner, turn, command, runtime, path, restart, close, data } =
    await agentFixture(page)
  const host = '127.42.0.2'
  const bob = await browser.newPage()
  try {
    await restart()
    await page.goto(base + '/auth/login')
    const project: Project = await json(
      await owner.post(base + '/api/projects', {
        data: { title: 'Meter', description: '', starter: 'blank' },
      }),
    )
    const probe = createServer().listen(0, host)
    await once(probe, 'listening')
    const address = probe.address()
    if (!address || typeof address === 'string') throw Error('Missing local port')
    const listen = host + ':' + address.port
    await new Promise<void>((resolve) => probe.close(() => resolve()))
    const file = join(dir, 'forwards.json')
    await writeFile(
      file,
      JSON.stringify([{ project: project.id, service: 'mqtt', protocol: 'tcp', listen }]),
    )
    Object.assign(auth.env, { LUMI_FORWARDS_FILE: file })
    await restart()
    await page.goto(base + '/auth/login')
    await runtime(project, 'network-off')
    const api = path(project) + '/services'
    const live = api + '?published=true'
    const read = () => owner.get(live).then(json)
    // A cold boot or suspension can hold the lifecycle lock longer than
    // an individual status read. Poll only through that transient response.
    async function observe() {
      const response = await owner.get(live)
      return response.status() === 503 ? {} : json(response)
    }
    async function edit(script: string) {
      const { last } = await turn(
        project,
        'Change meter',
        () => call('bash', { command: script }),
        () => say('Done'),
      )
      expect(last.warning).toBeFalsy()
    }
    const opts = {
      reconnectPeriod: 0,
      connectTimeout: 60000,
      username: 'test',
      password: 'local-fixture',
    }
    const url = 'mqtt://' + listen
    async function reading(value?: string, topic = 'reading') {
      const sub = await connectAsync(url, opts)
      try {
        const message = once(sub, 'message', { signal: AbortSignal.timeout(10000) })
        await sub.subscribeAsync(topic)
        if (value) {
          const pub = await connectAsync(url, opts)
          try {
            await pub.publishAsync(topic, value, { retain: topic === 'reading', qos: 1 })
          } finally {
            await pub.endAsync()
          }
        }
        const [received, body] = await message
        expect(received).toBe(topic)
        return body.toString()
      } finally {
        await sub.endAsync(true)
      }
    }
    async function crash(failures: number) {
      const client = await connectAsync(url, opts)
      const closed = once(client, 'close', { signal: AbortSignal.timeout(10000) })
      client.publish('fault', String(failures))
      await closed
    }
    await edit(await install())
    await expect
      .poll(async () => (await json(await owner.get(api))).report, { timeout: 15000 })
      .toMatchObject({ web: true, jobs: [{ state: 'listening' }] })
    await command(project, 'publish')
    await page.goto(base)
    await page.getByRole('button', { name: 'Services', exact: true }).click()
    const dialog = page.getByRole('dialog', { name: 'Services' })
    await dialog.getByRole('button', { name: 'Published app' }).click()
    const keep = dialog.getByRole('switch', { name: 'Keep running when idle' })
    await keep.click()
    await expect(keep).toBeEnabled({ timeout: 10000 })
    await expect(keep).toBeChecked()
    await dialog.getByLabel('Close').click()
    const first = await read()
    expect(first.alwaysOn).toBe(true)
    expect((await json(await owner.get(api))).alwaysOn).toBe(false)
    auth.username = 'Bob'
    await bob.goto(base + '/auth/login')
    for (const endpoint of [api, live]) {
      expect((await bob.request.get(endpoint)).status()).toBe(404)
      expect(
        (
          await bob.request.post(endpoint, {
            data: { action: 'keepRunning', release: first.release, enabled: false },
          })
        ).status(),
      ).toBe(404)
    }
    auth.username = 'Alice'
    await runtime(project, 'stop')
    await restart(3, 1)
    await page.goto(base + '/auth/login')
    await expect
      .poll(observe, { timeout: 75000 })
      .toMatchObject({ alwaysOn: true, report: { web: true, jobs: [{ state: 'listening' }] } })
    await delay(5200)
    const unattended = await read()
    expect(unattended.state).toBe('idle')
    expect(
      (await owner.post(path(project) + '/runtime', { data: { action: 'start' } })).status(),
    ).toBe(503)
    await expect(connectAsync(url, { ...opts, password: 'bad' })).rejects.toThrow(
      /authori|password/i,
    )
    const sample = String(Date.now())
    expect(await reading(sample)).toBe(sample)
    await crash(0)
    await expect.poll(observe, { timeout: 20000 }).toMatchObject({
      report: {
        generation: unattended.report.generation,
        web: true,
        jobs: [{ state: 'listening', retries: 1 }],
      },
    })
    expect(await reading()).toBe(sample)
    expect(await reading('after restart', 'live')).toBe('after restart')
    await restart()
    await page.goto(base + '/auth/login')
    await edit("echo '<h1>Second</h1>' > index.html")
    await command(project, 'publish')
    const second = await read()
    expect(second.alwaysOn).toBe(true)
    expect(
      (
        await owner.post(live, {
          data: { action: 'keepRunning', enabled: false, release: first.release },
        })
      ).status(),
    ).toBe(409)
    expect(await reading()).toBe(sample)
    await crash(3)
    await expect.poll(observe, { timeout: 25000 }).toMatchObject({
      report: { web: true, jobs: [{ state: 'failed', exitCode: 23, retries: 3 }] },
    })
    await page.goto(base)
    await page.getByRole('button', { name: 'Services', exact: true }).click()
    await dialog.getByRole('button', { name: 'Published app' }).click()
    await expect(dialog).toContainText('Last exit code 23')
    await dialog.getByRole('button', { name: 'Retry' }).click()
    await expect(dialog).toContainText('Listening on 1883', { timeout: 15000 })
    await dialog.getByLabel('Close').click()
    await edit("echo 'setInterval(() => {}, 1000)' > broker.mjs")
    expect(
      (
        await owner.post(path(project) + '/publish', { data: data(project), timeout: 150000 })
      ).status(),
    ).toBe(409)
    expect((await read()).release).toBe(second.release)
    expect(await reading()).toBe(sample)
    expect(await reading('after rollback', 'live')).toBe('after rollback')
    await runtime(project, 'stop')
    await restart(3, 1)
    await page.goto(base + '/auth/login')
    await expect
      .poll(observe, { timeout: 75000 })
      .toMatchObject({ alwaysOn: true, report: { web: true } })
    await json(
      await owner.post(live, {
        data: { action: 'keepRunning', release: second.release, enabled: false },
      }),
    )
    await expect
      .poll(observe, { timeout: 75000 })
      .toMatchObject({ state: 'suspended', report: null })
    expect(await reading()).toBe(sample)
    await crash(3)
    await expect
      .poll(observe, { timeout: 8000 })
      .toMatchObject({ report: { jobs: [{ state: 'retrying' }] } })
    await command(project, 'unpublish')
    await restart(3, 1)
    await page.goto(base + '/auth/login')
    expect(await read()).toBeNull()
    await expect(connectAsync(url, { ...opts, connectTimeout: 1000 })).rejects.toThrow()
    await runtime(project, 'start')
  } finally {
    await bob.close()
    await close()
  }
})
