import { test, expect } from '@playwright/test'
import { createHash } from 'node:crypto'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { oidcFixture } from './oidc-fixture'
import { startHost, json } from './agent-fixture'
import { binary } from './workspace'

test.skip(!binary.includes('/debug/'), 'Only debug builds allow a loopback HTTP issuer')

test('only named admins can inspect other owners, adjust capacity and review audits', async ({
  page,
  request,
}) => {
  const dir = await mkdtemp(join(tmpdir(), 'ops-'))
  const auth = await oidcFixture(dir)
  const admin =
    'oidc-' +
    createHash('sha256')
      .update(auth.env.LUMI_OIDC_ISSUER + '\0subject-Alice')
      .digest('hex')
  Object.assign(auth.env, { LUMI_ADMINS: admin, LUMI_LOG_READERS: 'local', LUMI_ALERT_DISK: '1' })
  const { base, shutdown } = await startHost(dir, { auth, limit: 3 })
  const api = base + '/api/operations'
  try {
    expect((await request.get(api)).status()).toBe(401)
    auth.username = 'Bob'
    await request.get(base + '/auth/login')
    const project = await json(
      await request.post(base + '/api/projects', {
        data: { title: 'Family photos', starter: 'blank', description: '' },
      }),
    )
    const { user } = await json(await request.get(base + '/api/session'))
    expect(await json(await request.get(base + '/api/status'))).not.toHaveProperty('operations')
    for (const path of ['', '/logs', '/history?step=5'])
      expect((await request.get(api + path)).status()).toBe(403)
    const change = { action: 'capacity', limit: 2, reason: 'Adjust limit', confirm: true }
    expect((await request.post(api + '/control', { data: change })).status()).toBe(403)
    auth.username = 'Alice'
    await page.goto(base + '/auth/login')
    const res = await page.request.get(api)
    expect(res.headers()['cache-control']).toContain('no-store')
    expect((await res.json()).private).toBe(false)
    expect((await page.request.post(api + '/output/' + project.id, { data: {} })).status()).toBe(
      403,
    )
    expect(
      (await page.request.post(api + '/control', { data: { ...change, confirm: false } })).status(),
    ).toBe(400)
    expect(
      (await page.request.post(api + '/control', { data: { ...change, limit: 4 } })).status(),
    ).toBe(400)
    await page.getByRole('button', { name: 'Operations' }).click()
    await expect(page.getByText('Host resources')).toBeVisible()
    await expect(page.getByText('Host information')).toBeVisible()
    await expect(page.getByText('Standard', { exact: true })).toBeVisible()
    await expect(page.getByText('Guest allocations')).toBeVisible()
    await expect(page.getByText(/2 vCPUs · .* host cores/)).toBeVisible({ timeout: 10000 })
    await page.getByLabel('Time range').selectOption({ label: 'Past day' })
    await page.getByRole('button', { name: 'Machines', exact: true }).click()
    await page.getByRole('button', { name: 'Family photos' }).click({ timeout: 10000 })
    await expect(page.getByText('Owner ' + user.id, { exact: false })).toBeVisible()
    await expect(page.getByText('0 wakes')).toBeVisible()
    await expect(page.getByRole('button', { name: 'Guest output' })).toHaveCount(0)
    await page.getByRole('button', { name: 'View logs' }).click()
    await expect(page.getByLabel('Filter by machine')).toHaveValue(project.id)
    await page.getByRole('button', { name: 'Storage', exact: true }).click()
    await page.getByLabel('New machine limit').fill('2')
    await page.getByRole('button', { name: 'Change limit' }).click()
    await expect(page.getByRole('button', { name: 'Confirm capacity' })).toBeDisabled()
    await page.getByLabel('Reason for the audit log').fill('Save room for the host')
    await page.getByRole('button', { name: 'Confirm capacity' }).click()
    await expect(page.getByRole('dialog')).toHaveCount(0)
    await page.getByRole('button', { name: 'Audit', exact: true }).click()
    await expect(page.getByText('Completed Set capacity to 2')).toBeVisible()
    await page.getByLabel('Search events').fill('Save room')
    await expect(page.getByText('Completed Set capacity to 2')).toHaveCount(0)
    await expect(page.getByText(/Requested Set capacity to 2/)).toBeVisible()
    await page.getByRole('button', { name: /^Alerts/ }).click()
    await expect(page.getByText(/Host thresholds are CPU .*disk 1%/)).toBeVisible()
    await page.setViewportSize({ width: 390, height: 800 })
    await page.getByRole('button', { name: 'Overview' }).click()
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390)
    await page.getByRole('button', { name: 'My workspace' }).click()
    await expect(page.getByRole('button', { name: 'Operations' })).toBeVisible()
  } finally {
    await shutdown()
    auth.close()
    await rm(dir, { force: true, recursive: true })
  }
})

test('a delayed guest log cannot replace output from another machine', async ({ page }) => {
  const dir = await mkdtemp(join(tmpdir(), 'ops-logs-'))
  const auth = await oidcFixture(dir)
  const admin =
    'oidc-' +
    createHash('sha256')
      .update(auth.env.LUMI_OIDC_ISSUER + '\0subject-Alice')
      .digest('hex')
  Object.assign(auth.env, { LUMI_ADMINS: admin, LUMI_LOG_READERS: admin })
  const { base, shutdown } = await startHost(dir, { auth })
  try {
    const api = base + '/api/operations'
    await page.goto(base + '/auth/login')
    const machines = ['First', 'Second'].map((title) => ({
      title,
      id: title,
      owner: admin,
      enabled: true,
      published: false,
      state: 'active',
      services: {},
      forwards: [],
      disk: 0,
    }))
    await page.route(api, async (route) => {
      const data = await (await route.fetch()).json()
      await route.fulfill({ json: { ...data, machines } })
    })
    let finish!: () => void
    const pending = new Promise<void>((resolve) => {
      finish = resolve
    })
    await page.route(api + '/output/First', async (route) => {
      await pending
      await route.fulfill({ json: { server: 'old result' } })
    })
    await page.route(api + '/output/Second', (route) =>
      route.fulfill({ json: { server: 'current result' } }),
    )
    await page.getByRole('button', { name: 'Operations' }).click()
    await page.getByRole('button', { name: 'Logs', exact: true }).click()
    const select = page.getByLabel('Filter by machine')
    await select.selectOption('First')
    const started = page.waitForRequest(api + '/output/First')
    const cancelled = page.waitForEvent(
      'requestfailed',
      (req) => req.url() === api + '/output/First',
    )
    await page.getByRole('button', { name: 'Guest output' }).click()
    await started
    await page.getByRole('button', { name: 'Close output' }).click()
    await select.selectOption('Second')
    await page.getByRole('button', { name: 'Guest output' }).click()
    const dialog = page.getByRole('dialog')
    await expect(dialog).toContainText('current result')
    finish()
    await cancelled
    await expect(dialog).toContainText('Second')
    await expect(dialog).toContainText('current result')
    await expect(dialog).not.toContainText('old result')
  } finally {
    await shutdown()
    auth.close()
    await rm(dir, { force: true, recursive: true })
  }
})
