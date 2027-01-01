import { expect, test } from '@playwright/test'
import { agentFixture, json } from './agent-fixture'

test('sampling sees guest resources and services without waking a suspended VM', async ({
  page,
}) => {
  const { auth, base, owner, restart, runtime, close } = await agentFixture(page)
  try {
    await restart()
    await page.goto(base + '/auth/login')
    const { user } = await json(await owner.get(base + '/api/session'))
    Object.assign(auth.env, { LUMI_ADMINS: user.id, LUMI_LOG_READERS: user.id })
    await restart(0, 2)
    await page.goto(base + '/auth/login')
    const project = await json(
      await owner.post(base + '/api/projects', {
        data: { title: 'Guest readings', description: '', starter: 'blank' },
      }),
    )
    const api = base + '/api/operations'
    const machine = async () => (await json(await owner.get(api))).machines?.[0]
    const output = () => owner.post(api + '/output/' + project.id, { data: {} })
    await runtime(project, 'start')
    await expect.poll(machine, { timeout: 55000, intervals: [2000] }).toMatchObject({
      id: project.id,
      wakeReason: 'studio start',
      uptime: expect.any(Number),
      rss: expect.any(Number),
      cpu: expect.any(Number),
      guest: {
        memory: expect.any(Number),
        disk: expect.any(Number),
        processes: expect.any(Array),
        report: { web: true },
      },
    })
    expect(await json(await output())).toHaveProperty('server')
    const boot = (await machine()).boot
    const stale = await owner.post(api + '/control', {
      data: {
        vm: project.id,
        boot: 'old',
        action: 'stop',
        confirm: true,
        reason: 'Check stale page',
      },
    })
    expect(stale.status()).toBe(409)
    const action = await owner.post(api + '/control', {
      data: {
        vm: project.id,
        boot,
        action: 'suspend',
        confirm: true,
        reason: 'Check idle monitoring',
      },
    })
    expect(action.ok(), await action.text()).toBeTruthy()
    await expect.poll(async () => (await machine()).state, { timeout: 15000 }).toBe('suspended')
    expect((await output()).status()).toBe(409)
    await expect
      .poll(async () => (await machine()).suspended, { timeout: 80000, intervals: [3000] })
      .toBeGreaterThan(0)
    expect(await runtime(project, 'status')).toMatchObject({ state: 'suspended' })
    const history = await json(await owner.get(api + '/history?step=5&vm=' + project.id))
    expect(history.wakes).toMatchObject({
      count: 1,
      completed: 1,
      reasons: [{ reason: 'studio start', count: 1 }],
    })
    expect(history.wakes.averageMs).toBeGreaterThan(0)
    const logs = await json(await owner.get(api + '/logs?vm=' + project.id))
    expect(logs).toEqual(
      expect.arrayContaining([expect.objectContaining({ message: 'Completed suspend' })]),
    )
  } finally {
    await close()
  }
})
