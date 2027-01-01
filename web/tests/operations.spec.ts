import { test, expect } from '@playwright/test'
import { createHash } from 'node:crypto'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { oidcFixture } from './oidc-fixture'
import { startHost, json } from './agent-fixture'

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
    await page.getByLabel('Time range').selectOption({ label: 'Past day' })
    await page.getByRole('button', { name: 'Machines', exact: true }).click()
    await page.getByRole('button', { name: 'Family photos' }).click({ timeout: 10000 })
    await expect(page.getByText('Owner ' + user.id, { exact: false })).toBeVisible()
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
