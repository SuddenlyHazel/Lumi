import type { Page } from '@playwright/test'
import { expect, test } from './workspace'

async function studio(page: Page, base: string, publishedVersion = 0) {
  const project = {
    id: 'cksu72iptg32dfqv5rakto3krqrap2pib33an44bq67a7lr6k73q',
    title: 'Notebook',
    description: '',
    starter: 'blank',
    revision: 6,
  }
  const app = { ready: true, version: 2, history: [] }
  const api = base + '/api/projects/' + project.id
  const port = new URL(base).port
  const launch = base + '/auth/app/'
  const publishedAt = Date.now() / 1000
  const other = {
    id: 'vbkb6wwpu6zvzz4ofzmwtsjcbk2cwga5aygjqemyjeceexwrvoaa',
    title: 'Team calendar',
    version: 1,
    publishedAt,
    mine: false,
  }
  const copy = {
    id: 'gb2i2jya4oiyajwwrx3xzhvy7sr73g4g6werytt756r5ivntlp4q',
    title: project.title,
    version: publishedVersion,
    active: publishedVersion > 0,
    publishedAt,
  }
  const actions: unknown[] = []
  await page.route(base + '/api/status', (route) =>
    route.fulfill({
      json: {
        agent: { ready: true, model: 'Test model' },
        vm: { status: 'KVM accessible' },
        frameSrc: 'http://*.localhost:' + port,
      },
    }),
  )
  await page.route(base + '/api/session', (route) =>
    route.fulfill({ json: { enabled: true, user: { id: 'alice', name: 'Alice' } } }),
  )
  await page.route(base + '/api/projects', (route) => route.fulfill({ json: [project] }))
  await page.route(api + '/app', (route) => route.fulfill({ json: app }))
  await page.route(api + '/runtime', (route) =>
    route.fulfill({
      json: {
        state: 'active',
        network: true,
        alwaysOn: false,
        url: `http://${project.id}.localhost:${port}/`,
      },
    }),
  )
  await page.route(launch + project.id, (route) =>
    route.fulfill({ contentType: 'text/html', body: '<input aria-label="Private note">' }),
  )
  await page.route(api + '/forwards', (route) => route.fulfill({ json: [] }))
  await page.route(api + '/publication', (route) =>
    route.fulfill({ json: copy.version ? copy : null }),
  )
  for (const action of ['publish', 'unpublish']) {
    await page.route(api + '/' + action, (route) => {
      actions.push([action, route.request().method(), route.request().postDataJSON()])
      copy.active = action === 'publish'
      if (copy.active) copy.version = app.version
      return route.fulfill({ json: copy })
    })
  }
  await page.route(base + '/api/published', (route) =>
    route.fulfill({ json: copy.active ? [{ ...copy, mine: true }, other] : [other] }),
  )
  await page.goto(base)
  const catalog = page.getByRole('region', { name: 'Published apps' })
  const mine = catalog.getByRole('link', { name: /Notebook/ })
  const shared = catalog.getByRole('link', { name: /Team calendar/ })
  const draft = page.getByRole('button', { name: /Notebook/ })
  const button = (name: string) => page.getByRole('button', { name, exact: true })
  const dialog = page.getByRole('dialog', { name: 'Publish app' })
  const open = dialog.getByRole('link', { name: 'Open published app' })
  return {
    api,
    project,
    app,
    actions,
    mine,
    shared,
    draft,
    button,
    dialog,
    open,
    url: launch + copy.id,
    otherUrl: launch + other.id,
  }
}

test('publish a private draft, open it from the catalog and update the same link', async ({
  page,
  context,
  workspace,
}) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write'])
  const { project, app, actions, mine, shared, draft, button, open, url, otherUrl } = await studio(
    page,
    workspace.base,
  )
  await expect(shared).toHaveJSProperty('href', otherUrl)
  await expect(mine).toHaveCount(0)
  await expect(page.getByRole('button', { name: /Team calendar/ })).toHaveCount(0)
  await draft.click()
  const input = page.frameLocator('iframe').getByLabel('Private note')
  await input.fill('In progress')
  await button('Publish').click()
  await expect(button('Publish version 2')).toBeEnabled()
  expect(actions).toEqual([])
  await button('Publish version 2').click()
  await expect(open).toHaveJSProperty('href', url)
  await button('Copy link').click()
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe(url)
  await button('Close').click()
  await expect(input).toHaveValue('In progress')
  await button('My workspace').click()
  await expect(mine).toHaveJSProperty('href', url)
  await context.route(url, (route) =>
    route.fulfill({ contentType: 'text/html', body: '<h1>Shared notes</h1>' }),
  )
  const tab = context.waitForEvent('page')
  await mine.click()
  const published = await tab
  await expect(published.getByRole('heading')).toHaveText('Shared notes')
  await published.close()

  // A private edit was saved in another tab since the initial publication.
  project.revision++
  app.version++
  await page.reload()
  await draft.click()
  await button('Publish').click()
  await expect(open).toHaveJSProperty('href', url)
  await button('Publish update').click()
  await expect(button('Republish version 3')).toBeEnabled()
  await expect(open).toHaveJSProperty('href', url)
  expect(actions).toEqual([
    ['publish', 'POST', { revision: 6 }],
    ['publish', 'POST', { revision: 7 }],
  ])
})

test('a failed update leaves the published link available until unpublish is confirmed on mobile', async ({
  page,
  workspace,
}) => {
  await page.setViewportSize({ width: 360, height: 800 })
  const { api, actions, draft, button, dialog, open, url, mine, shared } = await studio(
    page,
    workspace.base,
    1,
  )
  await page.route(api + '/publish', (route) =>
    route.fulfill({ status: 409, body: 'Another edit is in progress.' }),
  )
  await draft.click()
  await expect(button('Publish')).toBeInViewport()
  await button('Publish').click()
  await expect(button('Publish update')).toBeInViewport()
  await button('Publish update').click()
  await expect(dialog.getByRole('alert')).toContainText('Another edit is in progress.')
  await expect(open).toHaveJSProperty('href', url)
  await button('Unpublish').click()
  await button('Cancel').click()
  await expect(open).toHaveJSProperty('href', url)
  expect(actions).toEqual([])
  await button('Unpublish').click()
  await button('Confirm unpublish').click()
  await expect(button('Publish version 2')).toBeEnabled()
  expect(actions).toEqual([['unpublish', 'POST', { revision: 6 }]])
  await expect(open).toHaveCount(0)
  await button('Close').click()
  await button('My workspace').click()
  await expect(shared).toBeVisible()
  await expect(mine).toHaveCount(0)
  await expect(draft).toBeVisible()
  await expect(page.locator('body')).toHaveJSProperty('scrollWidth', 360)
})

test('publish shows operator-selected ports without an extra approval step', async ({
  page,
  workspace,
}) => {
  const { api, draft, button, dialog, actions } = await studio(page, workspace.base)
  await page.route(api + '/forwards', (route) =>
    route.fulfill({
      json: [
        { service: 'mqtt', protocol: 'tcp', listen: '127.42.0.2:1883' },
        { service: 'music', protocol: 'udp', listen: '127.42.0.2:9000' },
      ],
    }),
  )
  await draft.click()
  await button('Publish').click()
  const ports = dialog.getByRole('region', { name: 'Forwarded ports' })
  await expect(ports).toContainText('without Lumi sign-in')
  await expect(ports).toContainText('mqtt · TCP 127.42.0.2:1883')
  await expect(ports).toContainText('music · UDP 127.42.0.2:9000')
  await button('Publish version 2').click()
  await expect(button('Republish version 2')).toBeVisible()
  expect(actions).toHaveLength(1)
})

test('owners manage jobs and unpublish without opening the builder', async ({
  page,
  workspace,
}) => {
  const { api, button, mine, actions } = await studio(page, workspace.base, 2)
  const changes: unknown[] = []
  await page.route(api + '/services*', async (route) => {
    const request = route.request()
    if (request.method() === 'POST') changes.push(request.postDataJSON())
    if (!request.url().includes('published=true'))
      return route.fulfill({
        json: { state: 'suspended', alwaysOn: false, report: null, release: null },
      })
    const retried = changes.length > 1
    return route.fulfill({
      json: {
        state: 'active',
        alwaysOn: changes.length > 0,
        release: 'release',
        report: {
          web: true,
          generation: 'current',
          jobs: [
            {
              name: 'broker',
              supervised: true,
              port: 1883,
              state: retried ? 'listening' : 'failed',
              reason: 'exit',
              exitCode: 23,
              retries: retried ? 0 : 3,
              retryIn: null,
              events: [{ at: 123, state: 'failed' }],
            },
          ],
        },
      },
    })
  })
  await button('Services').click()
  const dialog = page.getByRole('dialog', { name: 'Services' })
  await expect(dialog).toContainText('Sleeping')
  await button('Published app').click()
  await expect(dialog).toContainText('Listening on 8080')
  await expect(dialog).toContainText('Last exit code 23')
  await dialog.getByRole('switch').click()
  await button('Retry').click()
  await expect(dialog).toContainText('Listening on 1883')
  expect(changes).toEqual([
    { action: 'keepRunning', enabled: true, release: 'release' },
    { action: 'retry', release: 'release', generation: 'current', name: 'broker' },
  ])
  await button('Unpublish').click()
  await button('Confirm unpublish').click()
  await expect(dialog).toBeHidden()
  await expect(mine).toHaveCount(0)
  expect(actions).toEqual([['unpublish', 'POST', { revision: 6, release: 'release' }]])
})
