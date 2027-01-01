import { expect, test } from './workspace'

const meterId = 'cksu72iptg32dfqv5rakto3krqrap2pib33an44bq67a7lr6k73q'
const monitorId = 'vbkb6wwpu6zvzz4ofzmwtsjcbk2cwga5aygjqemyjeceexwrvoaa'
const meter = {
  id: meterId,
  project: meterId,
  title: 'Meter',
  published: false,
  active: true,
  state: 'running',
  imports: {
    display: { project: monitorId, service: 'status', protocol: 'tcp', port: 19000 },
    sensor: { project: monitorId, service: 'readings', protocol: 'udp', port: 19001 },
  },
  exports: {},
  tcp: 0,
  udp: 0,
  drops: 0,
  wakeMs: null,
  error: null,
}
const monitor = {
  ...meter,
  id: monitorId,
  project: monitorId,
  title: 'Monitor',
  imports: {},
  exports: {
    status: { protocol: 'tcp', port: 9000 },
    readings: { protocol: 'udp', port: 9001 },
  },
  tcp: 2,
  udp: 1,
  drops: 3,
  wakeMs: 872,
}

test.beforeEach(async ({ page }) => {
  await page.route('**/api/status', (route) =>
    route.fulfill({ json: { vm: { version: 'Test', status: 'Ready' }, agent: { ready: false } } }),
  )
})

test('inspect private services, refresh open details and stop polling on close', async ({
  workspace,
  page,
}) => {
  let loads = 0
  let sleep = false
  await page.route('**/api/network', (route) => {
    loads++
    return route.fulfill({
      json: {
        apps: [meter, sleep ? { ...monitor, tcp: 0, udp: 0, state: 'sleeping' } : monitor],
      },
    })
  })
  await page.clock.install()
  await page.goto(workspace.base)
  const dialog = page.getByRole('dialog', { name: 'Network' })
  await page.getByRole('button', { name: 'Network' }).click()
  const totals = dialog.locator('dl').first().locator('dd')
  await expect(totals).toHaveText(['2', '1', '3'])
  await expect(dialog.getByText('Uses Monitor', { exact: true })).toBeVisible()
  await dialog.locator('summary').filter({ hasText: 'Meter' }).click()
  await expect(dialog.getByText('Monitor · status')).toBeVisible()
  await expect(dialog.getByText('TCP · display.lumi:19000')).toBeVisible()
  await expect(dialog.getByText('UDP · sensor.lumi:19001')).toBeVisible()
  await expect(dialog.getByText('3 dropped packets', { exact: true })).toBeVisible()
  await dialog.locator('summary').filter({ hasText: 'Offers status' }).click()
  await expect(dialog.getByText('TCP · Port 9000')).toBeVisible()
  await expect(dialog.getByText('UDP · Port 9001')).toBeVisible()
  await expect(dialog.getByText('Last wake-up took 872 ms.')).toBeVisible()
  await expect(
    dialog.getByText('2 TCP connections · 1 UDP conversation · 3 dropped packets'),
  ).toBeVisible()
  sleep = true
  await page.clock.fastForward(5100)
  await expect(totals).toHaveText(['0', '0', '3'])
  await expect(dialog.getByText('Sleeping', { exact: true })).toBeVisible()
  await expect(dialog.getByText('TCP · Port 9000')).toBeVisible()
  await dialog.getByRole('button', { name: 'Close' }).click()
  await expect(dialog).not.toBeVisible()
  const closedAt = loads
  await page.clock.fastForward(10100)
  expect(loads).toBe(closedAt)
})

test('resolve links within the correct environment and flag missing services', async ({
  workspace,
  page,
}) => {
  await page.route('**/api/session', (route) =>
    route.fulfill({ json: { enabled: true, user: { id: 'owner', name: 'Owner' } } }),
  )
  await page.route('**/api/published', (route) => route.fulfill({ json: [] }))
  let published = true
  await page.route('**/api/network', (route) =>
    route.fulfill({
      json: {
        apps: [
          meter,
          monitor,
          { ...meter, id: '56h5so354fakh7tnov7eiihhdni2cbl4fv6hiy662c2yifmzamxa', published: true },
          ...(published
            ? [
                {
                  ...monitor,
                  id: '6h6nhghe3hyth7fyb3hpytpcagemrn3oljnxnzz3zxp27mlckcdq',
                  published: true,
                  title: 'Power',
                  exports: { status: monitor.exports.status },
                },
              ]
            : []),
        ],
      },
    }),
  )
  await page.goto(workspace.base)
  await page.getByRole('button', { name: 'Network' }).click()
  const dialog = page.getByRole('dialog', { name: 'Network' })
  const apps = dialog.getByRole('region', { name: 'Published apps' })
  await expect(
    dialog.getByRole('region', { name: 'Drafts' }).getByText('Uses Monitor', { exact: true }),
  ).toBeVisible()
  await apps.locator('summary').filter({ hasText: 'Meter' }).click()
  await expect(apps.getByText('Power · status')).toBeVisible()
  await expect(apps.getByText('Service unavailable')).toBeVisible()
  await expect(apps).not.toContainText('Monitor')
  published = false
  await dialog.getByRole('button', { name: 'Refresh' }).click()
  await expect(apps.getByText('Not published')).toHaveCount(2)
  await expect(apps).not.toContainText('Monitor')
})

test('check a stopped app, retry failed loads and handle long names on mobile', async ({
  workspace,
  page,
}) => {
  await page.setViewportSize({ width: 360, height: 800 })
  await page.emulateMedia({ colorScheme: 'dark' })
  let online = false
  let empty = false
  const long = 'n'.repeat(63)
  await page.route('**/api/network', (route) =>
    online
      ? route.fulfill({
          json: {
            apps: empty
              ? []
              : [
                  { ...meter, imports: { [long]: meter.imports.display } },
                  {
                    ...monitor,
                    tcp: 0,
                    udp: 0,
                    state: 'stopped',
                    error: 'Service did not start.',
                    exports: { ...monitor.exports, [long]: monitor.exports.status },
                  },
                ],
          },
        })
      : route.fulfill({
          status: 503,
          headers: { 'X-Trace-Id': 'a'.repeat(32) },
          body: 'private data',
        }),
  )
  await page.goto(workspace.base)
  await page.evaluate(() => document.fonts.ready)
  await expect(page.locator('body')).toHaveJSProperty('scrollWidth', 360)
  await page.getByRole('button', { name: 'Network' }).click()
  const dialog = page.getByRole('dialog', { name: 'Network' })
  await expect(dialog.getByRole('alert')).toBeVisible()
  await expect(dialog.getByRole('button', { name: 'Copy error ID' })).toBeVisible()
  await expect(dialog).not.toContainText('private data')
  online = true
  await dialog.getByRole('button', { name: 'Try again' }).click()
  await dialog.locator('summary').filter({ hasText: 'Meter' }).click()
  await expect(dialog.getByText(long + '.lumi:19000')).toBeVisible()
  await dialog.locator('summary').filter({ hasText: 'Service did not start' }).click()
  await expect(dialog.getByText(/Start this app/)).toBeVisible()
  expect(
    await dialog.evaluate((el) =>
      [el, ...el.querySelectorAll('section,dl,summary')].every(
        (s) => s.scrollWidth <= s.clientWidth,
      ),
    ),
  ).toBe(true)
  empty = true
  await dialog.getByRole('button', { name: 'Refresh' }).click()
  await expect(dialog.getByRole('heading', { name: 'No services yet' })).toBeVisible()
  await expect(dialog.getByRole('alert')).toHaveCount(0)
})

test('hide the network inspector on hosts without VM support', async ({ workspace, page }) => {
  await page.route('**/api/status', (route) =>
    route.fulfill({ json: { vm: null, agent: { ready: false } } }),
  )
  await page.goto(workspace.base)
  await page.getByRole('button', { name: 'Local workspace' }).click()
  await expect(page.getByRole('dialog')).toContainText('Not included')
  await page.keyboard.press('Escape')
  await expect(page.getByRole('button', { name: 'Network' })).toHaveCount(0)
})

test('network distinguishes a pending mapping from a listening published port', async ({
  workspace,
  page,
}) => {
  const forwards = [{ service: 'readings', protocol: 'udp', listen: '127.42.0.2:9001' }]
  await page.route('**/api/network', (route) =>
    route.fulfill({
      json: {
        apps: [
          { ...monitor, forwards, listening: false },
          {
            ...monitor,
            id: meterId,
            forwards: [
              { ...forwards[0], listening: true },
              { service: 'status', protocol: 'tcp', listen: '127.42.0.2:9000', listening: false },
            ],
            published: true,
            listening: true,
            state: 'sleeping',
          },
        ],
      },
    }),
  )
  await page.goto(workspace.base)
  await page.getByRole('button', { name: 'Network' }).click()
  const dialog = page.getByRole('dialog', { name: 'Network' })
  const rows = dialog.locator('summary').filter({ hasText: 'Monitor' })
  await expect(rows).toHaveCount(2)
  await rows.first().click()
  await rows.last().click()
  await expect(dialog.getByText('These ports open when you publish this version.')).toBeVisible()
  await expect(dialog.getByText('These connections bypass Lumi sign-in.')).toBeVisible()
  await expect(dialog.getByText('127.42.0.2:9001')).toHaveCount(2)
  await expect(dialog.locator('dd').filter({ hasText: '127.42.0.2:9000' })).toContainText('Closed')
})

test('operators can review requests without owning any apps and keep edits across refreshes', async ({
  workspace,
  page,
}) => {
  await page.setViewportSize({ width: 360, height: 760 })
  await page.emulateMedia({ colorScheme: 'dark' })
  const owner = 'oidc-' + 'b'.repeat(64)
  const pending = {
    id: 17,
    owner,
    project: meterId,
    title: 'Instruments',
    service: 'music',
    protocol: 'tcp',
    port: 9001,
    reason: 'Connect a MIDI controller.',
    status: 'pending',
    listen: null,
    draft: true,
    published: true,
    listening: false,
    reserved: false,
  }
  let item: Omit<typeof pending, 'listen'> & { listen: string | null } = pending
  let operator = true
  let conflict = true
  await page.route('**/api/session', (r) =>
    r.fulfill({ json: { enabled: true, user: { id: owner, name: 'Bob' } } }),
  )
  await page.route('**/api/published', (r) => r.fulfill({ json: [] }))
  await page.route('**/api/network', (r) =>
    r.fulfill({ json: { apps: [], operator, requests: [item] } }),
  )
  await page.route('**/api/network/requests/17', (r) => {
    const body = r.request().postDataJSON()
    expect(r.request().method()).toBe('POST')
    if (body.action === 'approve') {
      expect(body).toEqual({ action: 'approve', expected: 'pending', listen: '127.0.0.2:19999' })
      if (conflict) return r.fulfill({ status: 409, body: 'Port is in use.' })
      item = { ...pending, status: 'approved', listen: body.listen, listening: true }
    } else {
      expect(body).toEqual({ action: 'revoke' })
      item = { ...pending, status: 'revoked' }
    }
    return r.fulfill({ json: { status: item.status } })
  })
  await page.goto(workspace.base)
  await page.getByRole('button', { name: 'Bob' }).click()
  await page.getByText('Lumi user ID').click()
  await expect(page.getByText(owner, { exact: true })).toBeVisible()
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: 'Network' }).click()
  const dialog = page.getByRole('dialog', { name: 'Network' })
  const port = dialog.getByRole('region', { name: 'Port requests' })
  await expect(dialog).not.toContainText('No services yet')
  await expect(port).toContainText(pending.reason)
  await port.getByText('Project and owner').click()
  await expect(port.getByText(owner, { exact: true })).toBeVisible()
  await port.getByText('Review port').click()
  await expect(port.getByLabel('Host IPv4 address')).toHaveValue('127.0.0.1')
  await expect(port.getByLabel('Host port')).toHaveValue('9001')
  await port.getByLabel('Host IPv4 address').fill('127.0.0.2')
  await port.getByLabel('Host port').fill('19999')
  await dialog.getByRole('button', { name: 'Refresh' }).click()
  await expect(port.getByLabel('Host port')).toHaveValue('19999')
  expect(await port.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
  await port.getByRole('button', { name: 'Approve' }).click()
  await expect(port.getByRole('alert')).toHaveText('Port is in use.')
  conflict = false
  await port.getByRole('button', { name: 'Approve' }).click()
  await expect(port).toContainText('Listening')
  await expect(port).toContainText('127.0.0.2:19999')
  // The app was unpublished and the host now uses its approved TCP port.
  item = { ...item, published: false, listening: false, reserved: true }
  await dialog.getByRole('button', { name: 'Refresh' }).click()
  await expect(port).toContainText('Blocked')
  await expect(port).toContainText('approve a different host port')
  await expect(port).not.toContainText('Opens on publication')
  await port.getByRole('button', { name: 'Revoke' }).click()
  await expect(port).toContainText('Revoked')
  await expect(port.getByText('Review port')).toBeVisible()
  operator = false
  item = pending
  await dialog.getByRole('button', { name: 'Refresh' }).click()
  await expect(port).toContainText('Pending')
  await expect(port).toContainText('LUMI_NETWORK_OPERATORS')
  await expect(port.getByText('Review port')).toHaveCount(0)
  await expect(port.getByRole('button')).toHaveCount(0)
})

test('an operator can change port policy before any requests arrive', async ({
  workspace,
  page,
}) => {
  await page.setViewportSize({ width: 360, height: 760 })
  let current: { revision: number; autoAccept: string | null } = { revision: 0, autoAccept: null }
  let operator = true
  await page.route('**/api/session', (r) =>
    r.fulfill({ json: { enabled: true, user: { id: 'oidc-owner', name: 'Bob' } } }),
  )
  await page.route('**/api/published', (r) => r.fulfill({ json: [] }))
  await page.route('**/api/network', (r) =>
    r.fulfill({
      json: {
        apps: [],
        operator,
        operatorConfigured: true,
        portPolicy: operator ? current : null,
        autoAccept: current.autoAccept !== null,
        requests: [],
      },
    }),
  )
  await page.route('**/api/network/policy', (r) => {
    expect(r.request().method()).toEqual('PUT')
    const body = r.request().postDataJSON()
    expect(body.revision).toEqual(current.revision)
    if (body.autoAccept === '0.0.0.0')
      return r.fulfill({
        status: 400,
        body: 'Choose a specific IPv4 address assigned to this host.',
      })
    current = { revision: body.revision + 1, autoAccept: body.autoAccept }
    return r.fulfill({ json: current })
  })
  await page.goto(workspace.base)
  await page.getByRole('button', { name: 'Network' }).click()
  const dialog = page.getByRole('dialog', { name: 'Network' })
  const policy = dialog.locator('summary').filter({ hasText: 'Port policy' })
  await expect(policy).toContainText('Manual review')
  await policy.click()
  const mode = dialog.getByLabel('New port requests')
  const save = dialog.getByRole('button', { name: 'Save policy' })
  await expect(save).toBeDisabled()
  await mode.selectOption({ label: 'Auto accept' })
  const ip = dialog.getByLabel('Host IPv4 address')
  await expect(ip).toHaveValue('127.0.0.1')
  await expect(dialog).toContainText('bypass Lumi sign-in')
  await ip.fill('0.0.0.0')
  await save.click()
  await expect(dialog.getByRole('alert')).toContainText('specific IPv4 address')
  await ip.fill('127.42.0.2')
  await dialog.getByRole('button', { name: 'Refresh' }).click()
  await expect(ip).toHaveValue('127.42.0.2')
  expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
  await save.click()
  await expect(policy).toContainText('Auto accept · 127.42.0.2')
  await policy.click()
  await mode.selectOption({ label: 'Manual review' })
  await save.click()
  await expect(policy).toContainText('Manual review')
  expect(current).toEqual({ revision: 2, autoAccept: null })
  operator = false
  await dialog.getByRole('button', { name: 'Refresh' }).click()
  await expect(policy).toHaveCount(0)
})
