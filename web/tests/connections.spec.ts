import type { APIRequestContext } from '@playwright/test'
import { expect, mockAgent, test } from './workspace'

const service = { name: 'FORECAST_TOKEN', host: 'api.forecast.example' }
const key = 'fake-private-forecast-credential'

async function createProject(request: APIRequestContext, base: string, title: string) {
  const response = await request.post(base + '/api/projects', {
    data: { title, description: '', starter: 'blank' },
  })
  expect(response.ok()).toBe(true)
  return response.json()
}

test.beforeEach(async ({ workspace, request }) => {
  const { vm } = await (await request.get(workspace.base + '/api/status')).json()
  test.skip(!vm, 'This build does not include the Connections API')
})

test('a saved key is private until connected and app access can be revoked', async ({
  workspace,
  page,
  request,
}) => {
  const { base } = workspace
  const projects = base + '/api/projects'
  const connections = base + '/api/connections'
  const { id } = await createProject(request, base, 'Garden')
  const { id: other } = await createProject(request, base, 'Kitchen')
  const list = async (project: string) =>
    (await request.get(projects + '/' + project + '/connections')).json()

  // Exercise the real vault and grants without starting a VM or calling a provider.
  const port = await mockAgent(page, base)
  const url = `http://${id}.localhost:${port}/`
  await page.route(projects + '/' + id + '/app', (route) =>
    route.fulfill({ json: { ready: true, version: 1, history: [] } }),
  )
  await page.route(projects + '/' + id + '/runtime', (route) =>
    route.fulfill({ json: { state: 'active', alwaysOn: false, network: true, url } }),
  )
  await page.route(url, async (route) => {
    const [grant] = await list(id)
    return route.fulfill({
      contentType: 'text/html',
      body: grant?.enabled ? 'Connected' : 'Offline',
    })
  })
  await page.goto(base)
  const button = (name: string) => page.getByRole('button', { name, exact: true })
  const dialog = page.getByRole('dialog', { name: 'Connections' })
  const secret = dialog.getByLabel('API key or token')
  await button('Connections').click()
  await button('Add connection').click()
  await dialog.getByLabel('Service host').fill(service.host)
  await dialog.getByLabel('Service host').press('Tab')
  await expect(dialog.getByLabel('Connection name')).toHaveValue(service.name)
  await expect(secret).toHaveAttribute('type', 'password')
  await secret.fill(key)
  const created = page.waitForResponse(
    (res) => res.url() === connections && res.request().method() === 'POST',
  )
  await button('Save connection').click()
  expect((await created).ok()).toBe(true)
  await expect(button('Replace key')).toBeVisible()
  const library = await request.get(connections)
  expect(library.headers()['cache-control']).toBe('no-store')
  const items = await library.json()
  expect(items).toEqual([{ ...service, id: expect.any(String), enabled: false }])
  const [item] = items
  expect(await list(id)).toEqual(items)

  await button('Replace key').click()
  await expect(secret).toHaveValue('')
  await secret.fill(key + '-rotated')
  const rotated = page.waitForResponse(
    (res) => res.url() === connections + '/' + item.id && res.request().method() === 'PUT',
  )
  await button('Save new key').click()
  const response = await rotated
  expect(response.ok()).toBe(true)
  expect(response.request().postDataJSON()).toEqual({ secret: key + '-rotated' })
  await dialog.getByRole('button', { name: 'Close' }).click()

  await page.getByRole('button', { name: /Garden/ }).click()
  const app = page.frameLocator('iframe').locator('body')
  await expect(app).toHaveText('Offline')
  await button('Connections').click()
  await button('Connect').click()
  await expect(button('Disconnect')).toBeVisible()
  await expect(app).toHaveText('Connected')
  expect(await list(id)).toEqual([{ ...item, enabled: true }])
  expect(await list(other)).toEqual(items)
  const external = await request.delete(connections + '/' + item.id, {
    headers: { Origin: url.slice(0, -1) },
  })
  expect(external.status()).toBe(403)
  await button('Disconnect').click()
  await expect(button('Connect')).toBeVisible()
  await expect(app).toHaveText('Offline')
  expect(await list(id)).toEqual(items)
  await dialog.getByRole('button', { name: 'Close' }).click()
  await button('My workspace').click()
  await button('Connections').click()
  await button('Delete').click()
  const deleted = page.waitForResponse(
    (res) => res.url() === connections + '/' + item.id && res.request().method() === 'DELETE',
  )
  await button('Delete connection').click()
  expect((await deleted).ok()).toBe(true)
  await expect(button('Replace key')).toHaveCount(0)
  expect(await (await request.get(connections)).json()).toEqual([])
  expect(await list(id)).toEqual([])
})

test('a request in chat requires a separate form and keeps the key out of messages', async ({
  workspace,
  request,
  page,
}) => {
  const { base } = workspace
  const project = await createProject(request, base, 'Weather')
  const path = base + '/api/projects/' + project.id
  await mockAgent(page, base)
  await page.route(path + '/runtime', (route) =>
    route.fulfill({ json: { state: 'stopped', alwaysOn: false, network: true, url: null } }),
  )
  const destinations: string[] = []
  page.on('request', (req) => {
    if (req.postData()?.includes(key) || req.url().includes(key)) destinations.push(req.url())
  })
  await page.route(path + '/agent', (route) => {
    const { prompt, revision } = route.request().postDataJSON()
    const suggestion = prompt === 'Continue' ? { ...service, host: 'another.example' } : service
    const history = [
      { role: 'user', content: prompt },
      { role: 'assistant', content: 'I need weather access.', connectionRequests: [suggestion] },
    ]
    const result = {
      project: { ...project, revision: revision + 1 },
      app: { ready: false, history },
    }
    return route.fulfill({
      contentType: 'application/x-ndjson',
      body:
        JSON.stringify({ connectionRequest: suggestion }) + '\n' + JSON.stringify(result) + '\n',
    })
  })
  await page.setViewportSize({ width: 360, height: 800 })
  await page.goto(base)
  await page.getByRole('button', { name: /Weather/ }).click()
  const message = page.getByLabel('Message Lumi')
  await message.fill('Show the forecast')
  await message.press('Enter')
  await page.getByRole('button', { name: 'Review connection' }).click()
  const dialog = page.getByRole('dialog', { name: 'Connections' })
  await expect(dialog.getByLabel('Service host')).toHaveValue(service.host)
  await expect(dialog.getByLabel('Connection name')).toHaveValue(service.name)
  expect(await (await request.get(path + '/connections')).json()).toEqual([])
  await dialog.getByLabel('API key or token').fill(key)
  await dialog.getByRole('button', { name: 'Save and connect' }).click()
  await expect(dialog.getByRole('button', { name: 'Disconnect' })).toBeVisible()
  expect(await (await request.get(path + '/connections')).json()).toEqual([
    { ...service, id: expect.any(String), enabled: true },
  ])
  await dialog.getByRole('button', { name: 'Close' }).click()
  await expect(page.getByRole('log')).not.toContainText(key)
  await expect(message).not.toHaveValue(new RegExp(key))

  // A subsequent suggestion cannot silently redirect an existing key to a different host.
  await message.fill('Continue')
  await message.press('Enter')
  await expect(page.getByRole('log')).toContainText('another.example')
  await page.getByRole('button', { name: 'Review connection' }).click()
  await expect(dialog.getByRole('alert')).toContainText('different service')
  await expect(dialog.getByLabel('API key or token')).toHaveCount(0)
  expect(await (await request.get(path + '/connections')).json()).toEqual([
    { ...service, id: expect.any(String), enabled: true },
  ])
  expect(destinations).toEqual([base + '/api/connections'])
  expect(await page.evaluate(() => JSON.stringify([localStorage, sessionStorage]))).not.toContain(
    key,
  )
})
