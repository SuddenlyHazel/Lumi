import { expect, test, type APIRequestContext } from '@playwright/test'
import { agentFixture, call, json, say, type Project } from './agent-fixture'

async function create(owner: APIRequestContext, base: string, title: string): Promise<Project> {
  return json(
    await owner.post(base + '/api/projects', {
      data: { title, description: '', starter: 'blank' },
    }),
  )
}

test('rotating credentials preserves always-on capacity until the owner releases it', async ({
  page,
}) => {
  const { base, owner, path, runtime, restart, close } = await agentFixture(page)
  try {
    await restart(0, 1)
    await page.goto(base + '/auth/login')
    const a = await create(owner, base, 'First')
    const b = await create(owner, base, 'Second')
    const connection = await json(
      await owner.post(base + '/api/connections', {
        data: {
          projectId: a.id,
          name: 'TEST_TOKEN',
          host: 'api.example.org',
          secret: 'initial',
        },
      }),
    )
    const url = base + '/api/connections/' + connection.id
    const rotate = async (secret: string) =>
      json(await owner.put(url, { data: { secret }, timeout: 120000 }))

    await runtime(a, 'always-on')
    await rotate('replacement')
    const denied = await owner.post(path(b) + '/runtime', { data: { action: 'always-on' } })
    expect(denied.status()).toBe(503)
    expect((await owner.get(path(b) + '/runtime').then(json)).alwaysOn).toBe(false)

    // The first VM is offline between rotation and the next health check.
    // Turning off always-on must make its reservation available immediately.
    await runtime(a, 'auto')
    await runtime(b, 'always-on')
    // The first VM still accepts service wakes, but has no paused checkpoint.
    // Neither another rotation nor an explicit stop needs a spare slot.
    await rotate('another-replacement')
    await runtime(a, 'stop')
    await json(await owner.delete(url))
    await restart(0, 1)
    await page.goto(base + '/auth/login')
    expect(await runtime(a, 'status')).toMatchObject({ state: 'stopped', alwaysOn: false })
    expect((await runtime(b, 'status')).alwaysOn).toBe(true)
  } finally {
    await close()
  }
})

test('the machine limit includes forks and publications and rejects an extra always-on draft', async ({
  page,
}) => {
  const { base, owner, path, turn, command, runtime, restart, close } = await agentFixture(page)
  const attempt = (p: Project, command: string, data: object) =>
    owner.post(path(p) + '/' + command, { data, timeout: 120000 })
  async function refused(p: Project, command: string, data: object) {
    const response = await attempt(p, command, data)
    expect(response.status()).toBe(503)
    expect(response.headers()['retry-after']).toBe('10')
    expect(await response.text()).toContain('busy')
  }
  try {
    await restart(0, 2)
    await page.goto(base + '/auth/login')
    const first = await create(owner, base, 'First')
    const second = await create(owner, base, 'Second')
    const third = await create(owner, base, 'Third')
    // Three requests for the same guest need one reservation.
    await Promise.all([
      runtime(first, 'start'),
      runtime(first, 'start'),
      runtime(first, 'always-on'),
    ])
    await turn(
      first,
      'Make a test app',
      () => call('bash', { command: "echo '<h1>Ready</h1>' > index.html" }),
      () => say('Done'),
    )
    await runtime(second, 'start')
    await refused(third, 'runtime', { action: 'always-on' })
    expect((await owner.get(path(third) + '/runtime').then(json)).alwaysOn).toBe(false)
    await refused(first, 'fork', { revision: first.revision })
    await refused(first, 'publish', { revision: first.revision })
    await runtime(second, 'stop')
    const publication = await command(first, 'publish')
    await refused(third, 'runtime', { action: 'start' })
    const updated = await command(first, 'publish')
    expect(updated.id).toBe(publication.id)
    await page.goto(base + '/auth/app/' + publication.id)
    await expect(page.getByRole('heading', { name: 'Ready' })).toBeVisible()
    // A restart leaves the publication offline. Fill both slots with drafts
    // before trying to replace the publication, then revoke it at capacity.
    await restart(0, 2)
    await page.goto(base + '/auth/login')
    expect((await owner.get(path(first) + '/runtime').then(json)).alwaysOn).toBe(true)
    await runtime(second, 'start')
    await refused(third, 'runtime', { action: 'start' })
    await refused(first, 'publish', { revision: first.revision })
    const revoked = await command(first, 'unpublish')
    expect(revoked.active).toBe(false)
    expect((await owner.get(base + '/auth/app/' + publication.id)).status()).toBe(404)
    await runtime(second, 'suspend')
    await runtime(third, 'start')
  } finally {
    await close()
  }
})
