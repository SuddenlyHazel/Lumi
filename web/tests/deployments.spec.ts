import { expect, test } from '@playwright/test'
import { randomUUID } from 'node:crypto'
import { join } from 'node:path'
import { agentFixture, call, json, say, secret, type Project } from './agent-fixture'

// Each build has an observable ID. Rolling back must serve the exact saved artifact.
const manifest = {
  build: 'mkdir -p dist && cat /proc/sys/kernel/random/uuid > dist/build.txt',
  artifacts: ['dist/'],
}

const meter = {
  ...manifest,
  jobs: ['python3 service.py'],
  exports: {
    meter: { protocol: 'tcp', port: 9000 },
    readings: { protocol: 'udp', port: 9000 },
  },
}

// A test on the first turn can only succeed if the unsaved files reach a fresh,
// offline VM. Use the same port for TCP and UDP to exercise both checks.
const create = `set -e
test -n "$READINGS_TOKEN"
touch /data/draft-only
echo '<h1>First</h1>' > index.html
cat > check.sh <<'SH'
set -e
test -z "$READINGS_TOKEN"
test ! -e /data/draft-only
test ! -e /data/lumi-store.sqlite3
test ! -e "$HOME/.lumi-agent/session.jsonl"
test ! -e /opt/lumi/network-auth
test ! -e /run/lumi/network.sock
awk 'NR>1 && $2=="00000000" {exit 1}' /proc/net/route
test -s dist/build.txt
SH
cat > service.py <<'PY'
import signal, socket
tcp = socket.socket()
tcp.bind(('127.0.0.1', 9000))
tcp.listen()
udp = socket.socket(type=socket.SOCK_DGRAM)
udp.bind(('127.0.0.1', 9000))
signal.pause()
PY
cat > lumi.json <<'JSON'
${JSON.stringify({ ...meter, install: 'sh check.sh' })}
JSON`

// Only the owner should see this live record in installation diagnostics.
const broken = `cat > fail.py <<'PY'
import sqlite3
db = sqlite3.connect('/data/lumi-store.sqlite3')
print(db.execute("SELECT value FROM records WHERE name='note'").fetchone()[0])
print('API_TOKEN=fixture-password')
raise SystemExit(17)
PY
echo '{"install":"python3 fail.py"}' > lumi.json`

function toolResult(input: string) {
  const replies = JSON.parse(input).filter(
    (item: { type: string }) => item.type === 'function_call_output',
  )
  return JSON.parse(replies.at(-1).output)
}

test('test working changes, diagnose a failed release privately and roll back without rebuilding', async ({
  page,
  browser,
}) => {
  const { dir, auth, base, owner, path, data, turn, restart, close } = await agentFixture(page)
  const reader = await browser.newPage()
  try {
    await restart(0, 2)
    await page.goto(base + '/auth/login')
    const p: Project = await json(
      await owner.post(base + '/api/projects', {
        data: { title: 'Meter', description: '', starter: 'blank' },
      }),
    )
    const attempts = path(p) + '/deployments'
    const releases = path(p) + '/releases'
    const publication = () => owner.get(path(p) + '/publication').then(json)
    const deploy = async (rollbackId?: string) => {
      const release = (await publication())?.release ?? 'unpublished'
      const response = await owner.post(attempts, { data: { ...data(p), rollbackId, release } })
      expect(response.status(), await response.text()).toBe(202)
      const { id } = await response.json()
      const read = () => owner.get(attempts + '/' + id).then(json)
      expect(await read()).toMatchObject({ id, status: 'running' })
      expect((await owner.post(attempts, { data: data(p) })).status()).toBe(409)
      await expect.poll(async () => (await read()).status, { timeout: 120000 }).not.toBe('running')
      return read()
    }
    await json(
      await owner.post(base + '/api/connections', {
        data: { name: 'READINGS_TOKEN', host: 'api.example.com', secret, projectId: p.id },
      }),
    )
    await turn(
      p,
      'Test the meter before saving.',
      () => call('bash', { command: create }),
      () => call('test_deployment', {}),
      (input) => {
        const result = toolResult(input)
        expect(result).toMatchObject({
          kind: 'test',
          status: 'succeeded',
          availability: 'unchanged',
        })
        for (const stage of ['build', 'install', 'services', 'http', 'cleanup']) {
          expect(result.stages).toContainEqual(
            expect.objectContaining({ stage, status: 'succeeded' }),
          )
        }
        return call('write', {
          path: 'lumi.json',
          content: JSON.stringify({ ...meter, install: 'echo missing-library; exit 14' }),
        })
      },
      () => call('test_deployment', {}),
      (input) => {
        const result = toolResult(input)
        expect(result.status).toBe('failed')
        expect(result.stages).toContainEqual(
          expect.objectContaining({ stage: 'install', exitCode: 14 }),
        )
        expect(result.stages.at(-1)).toMatchObject({ stage: 'cleanup', status: 'succeeded' })
        expect(JSON.stringify(result)).not.toContain('missing-library')
        return say('The installer failed.')
      },
    )
    expect(await publication()).toBeNull()
    expect(await owner.get(releases).then(json)).toEqual([])

    // Publishing needs the slot that the disposable VM used.
    const initial = await deploy()
    expect(initial).toMatchObject({ status: 'failed', availability: 'unpublished' })
    expect(initial.stages).toContainEqual(
      expect.objectContaining({
        stage: 'install',
        status: 'failed',
        exitCode: 14,
        output: expect.stringContaining('missing-library'),
      }),
    )
    expect(initial.stages.at(-1)).toMatchObject({ stage: 'cleanup', status: 'succeeded' })
    expect(await publication()).toBeNull()
    expect(await owner.get(releases).then(json)).toEqual([])
    await turn(
      p,
      'Remove the failed installer.',
      () => call('write', { path: 'lumi.json', content: JSON.stringify(meter) }),
      () => say('Ready.'),
    )
    const first = await deploy()
    expect(first).toMatchObject({
      kind: 'publish',
      status: 'succeeded',
      version: 2,
      availability: 'live',
    })
    const app = await publication()
    const services = async () => {
      const { apps } = await owner.get(base + '/api/network').then(json)
      return apps.find(({ id }: Project) => id === app.id).exports
    }
    expect(await services()).toEqual(meter.exports)
    const link = base + '/auth/app/' + app.id
    const artifact = () => page.evaluate(async () => (await fetch('/dist/build.txt')).text())
    const note = randomUUID()
    await page.goto(link)
    const original = await artifact()
    expect(original.trim()).toMatch(/^[0-9a-f-]{36}$/)
    expect(
      await page.evaluate(async (value) => {
        const response = await fetch('/lumi/storage?key=note', {
          method: 'PUT',
          body: JSON.stringify(value),
        })
        return response.status
      }, note),
    ).toBe(204)

    // The live app and the draft now occupy both slots.
    await turn(
      p,
      'Try an update.',
      () => call('bash', { command: broken }),
      () => call('test_deployment', {}),
      (input) => {
        expect(toolResult(input)).toMatchObject({
          kind: 'test',
          status: 'failed',
          availability: 'unchanged',
          error: expect.stringContaining('busy'),
          stages: [{ stage: 'prepare', status: 'failed' }],
        })
        return say('The test could not run.')
      },
    )
    const failed = await deploy()
    expect(failed).toMatchObject({ status: 'failed', availability: 'restored' })
    expect(failed.stages).toContainEqual(
      expect.objectContaining({
        stage: 'install',
        status: 'failed',
        exitCode: 17,
        output: expect.stringContaining(note),
      }),
    )
    expect(JSON.stringify(failed)).not.toContain('fixture-password')
    expect(JSON.stringify(await owner.get(attempts).then(json))).not.toContain(note)
    expect(await publication()).toEqual(app)
    await page.reload()
    expect(await artifact()).toBe(original)

    auth.username = 'Bob'
    await reader.goto(base + '/auth/login')
    for (const url of [attempts, attempts + '/' + failed.id, releases]) {
      expect((await reader.request.get(url)).status()).toBe(404)
    }
    expect(
      (
        await reader.request.post(attempts, { data: { ...data(p), rollbackId: first.id } })
      ).status(),
    ).toBe(404)
    auth.username = 'Alice'

    await turn(
      p,
      'Inspect the failure and fix the installer.',
      () => call('list_deployments', {}),
      (input) => {
        expect(input).not.toContain(note)
        expect(toolResult(input)).toContainEqual(expect.objectContaining({ id: failed.id }))
        return call('get_deployment', { id: failed.id })
      },
      (input) => {
        expect(input).not.toContain(note)
        expect(toolResult(input).stages).toContainEqual(
          expect.objectContaining({ stage: 'install', exitCode: 17 }),
        )
        return call('bash', {
          command: `echo '${JSON.stringify(manifest)}' > lumi.json
echo '<h1>Second</h1>' > index.html`,
        })
      },
      () => say('Fixed.'),
    )
    expect(await publication()).toEqual(app)
    const second = await deploy()
    expect(second).toMatchObject({ status: 'succeeded', version: 4 })
    expect(await services()).toEqual({})
    // A confirmation left open in another tab still has the first release's tag.
    const stale = { ...data(p), release: app.release }
    expect(
      (await owner.post(attempts, { data: { ...stale, rollbackId: first.id } })).status(),
    ).toBe(409)
    expect((await owner.post(path(p) + '/unpublish', { data: stale })).status()).toBe(409)
    await page.reload()
    await expect(page.getByRole('heading')).toHaveText('Second')
    const updated = await artifact()
    expect(updated).not.toBe(original)
    const history = await owner.get(releases).then(json)
    expect(history).toHaveLength(2)
    expect(history).toContainEqual(expect.objectContaining({ id: first.id, current: false }))
    expect(history).toContainEqual(expect.objectContaining({ id: second.id, current: true }))

    // Reject the final host commit after the selected release starts. The host
    // must reopen the newer code and leave its history and services intact.
    const { DatabaseSync } = await import('node:sqlite')
    const db = new DatabaseSync(join(dir, 'lumi.sqlite3'))
    try {
      db.exec(`CREATE TRIGGER reject_rollback BEFORE UPDATE ON publications WHEN NEW.version=2
        BEGIN SELECT RAISE(ABORT, 'fixture'); END`)
      expect(await deploy(first.id)).toMatchObject({
        kind: 'rollback',
        status: 'failed',
        availability: 'restored',
      })
      db.exec('DROP TRIGGER reject_rollback')
    } finally {
      db.close()
    }
    expect(await owner.get(releases).then(json)).toEqual(history)
    expect(await services()).toEqual({})
    await page.reload()
    expect(await artifact()).toBe(updated)

    const restored = await deploy(first.id)
    expect(restored).toMatchObject({
      kind: 'rollback',
      status: 'succeeded',
      availability: 'live',
      version: 2,
      releaseCommit: first.releaseCommit,
    })
    expect(restored.stages).not.toContainEqual(expect.objectContaining({ stage: 'build' }))
    expect(await publication()).toMatchObject({ id: app.id, version: 2, active: true })
    expect(await services()).toEqual(meter.exports)
    await page.reload()
    await expect(page.getByRole('heading')).toHaveText('First')
    expect(await artifact()).toBe(original)
    expect(await page.evaluate(async () => (await fetch('/lumi/storage?key=note')).json())).toBe(
      note,
    )
  } finally {
    await reader.close()
    await close()
  }
})
