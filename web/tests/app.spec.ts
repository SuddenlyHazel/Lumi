import { expect, test, binary, mockAgent } from './workspace'
import { spawn } from 'node:child_process'
import { createInterface } from 'node:readline'
import { once } from 'node:events'

for (const width of [1440, 390]) {
  test('compose, preview and edit at ' + width, async ({ workspace, page }) => {
    const errors: string[] = []
    page.on('pageerror', (error) => errors.push(error.message))
    page.on('console', (event) => {
      if (event.type() === 'error') errors.push(event.text())
    })
    await page.setViewportSize({ width, height: 900 })
    await page.goto(workspace.base)
    await expect(page.locator('.ready')).toBeVisible()
    await page.evaluate(() => document.fonts.ready)
    if (process.env.LUMI_SHOTS)
      await page.screenshot({
        path: process.env.LUMI_SHOTS + '/home-' + width + '.png',
        fullPage: true,
      })
    await page.getByRole('button', { name: 'Local workspace' }).click()
    await expect(page.getByRole('dialog')).toContainText('SQLite')
    await page.keyboard.press('Escape')
    await page.getByRole('button', { name: /Home energy/ }).click()
    await expect(page.locator('canvas')).toBeVisible()
    const plot = page.getByRole('img', { name: /kWh/ })
    const initial = await plot.getAttribute('aria-label')
    await page.getByText('Try another sample').click()
    await expect(plot).not.toHaveAttribute('aria-label', initial!)
    await expect(page.locator('body')).toHaveJSProperty('scrollWidth', width)
    if (process.env.LUMI_SHOTS)
      await page.screenshot({
        path: process.env.LUMI_SHOTS + '/editor-' + width + '.png',
        fullPage: true,
      })
    await page.getByLabel('App name').fill('Kitchen readings')
    await page.getByRole('button', { name: 'Save draft' }).click()
    await expect(page.getByText('Revision 1', { exact: false })).toBeVisible()
    await page.getByLabel('Description').fill('Morning power')
    await page.getByRole('button', { name: 'Save draft' }).click()
    await expect(page.getByText('Revision 2', { exact: false })).toBeVisible()
    await page.reload()
    await page.getByText('Kitchen readings').click()
    await expect(page.getByLabel('Description')).toHaveValue('Morning power')
    await page.getByText('My workspace').click()
    await page.getByLabel('App idea').fill('Track monthly groceries')
    await page.getByRole('button', { name: 'Create draft' }).click()
    await expect(page.getByText('Draft saved')).toBeVisible()
    await expect(page.getByLabel('App name')).toHaveValue('Track monthly groceries')
    const starter = page.getByLabel('Starter')
    await starter.selectOption('spending')
    await expect(page.getByRole('img', { name: /USD/ })).toBeVisible()
    await starter.selectOption('focus')
    await expect(page.getByRole('img', { name: /hours/ })).toBeVisible()
    await starter.selectOption('blank')
    await expect(page.locator('canvas')).toHaveCount(0)
    await expect(page.getByText('Revision 1 · Saved locally')).toBeVisible()
    expect(errors).toEqual([])
  })
}

test('MCP tools are scoped to the selected project', async ({ workspace, request }) => {
  async function create(title: string) {
    const response = await request.post(workspace.base + '/api/projects', {
      data: { title, description: '', starter: 'blank' },
    })
    expect(response.ok()).toBeTruthy()
    return response.json()
  }
  const allowed = await create('Allowed')
  const other = await create('Private')
  const proc = spawn(binary, ['mcp', '--project', allowed.id, '--data-dir', workspace.dir], {
    cwd: workspace.dir,
    stdio: ['pipe', 'pipe', 'inherit'],
  })
  const exited = once(proc, 'exit')
  const lines = createInterface({ input: proc.stdout })[Symbol.asyncIterator]()
  async function rpc(method: string, params: unknown, id?: number) {
    proc.stdin.write(JSON.stringify({ jsonrpc: '2.0', method, params, id }) + '\n')
    if (!id) return
    const line = await lines.next()
    if (line.done) throw Error('MCP connection closed')
    const response = JSON.parse(line.value)
    expect(response.id).toEqual(id)
    return response.result
  }
  try {
    await rpc(
      'initialize',
      {
        protocolVersion: '2025-06-18',
        capabilities: {},
        clientInfo: { name: 'lumi-test', version: '0.1' },
      },
      1,
    )
    await rpc('notifications/initialized', {})
    const { tools } = await rpc('tools/list', {}, 2)
    expect(tools.map((t: { name: string }) => t.name).sort()).toEqual([
      'discover_services',
      'get_deployment',
      'list_deployments',
      'list_port_requests',
      'project_context',
      'request_port',
    ])
    for (const tool of tools) {
      expect(tool.annotations.readOnlyHint).toBe(tool.name !== 'request_port')
    }
    const ctx = await rpc('tools/call', { name: 'project_context', arguments: {} }, 3)
    expect(JSON.parse(ctx.content[0].text)).toEqual(allowed)
    const attempt = await rpc(
      'tools/call',
      { name: 'project_context', arguments: { project: other.id } },
      4,
    )
    expect(JSON.stringify(attempt ?? {})).not.toContain('Private')
    const services = await rpc('tools/call', { name: 'discover_services', arguments: {} }, 5)
    expect(JSON.parse(services.content[0].text)).toEqual([])
    const local = await rpc(
      'tools/call',
      {
        name: 'request_port',
        arguments: {
          service: 'music',
          protocol: 'udp',
          port: 9000,
          reason: 'Controller',
        },
      },
      6,
    )
    expect(local.isError).toBe(true)
    expect(local.content[0].text).toContain('signed-in workspace')
    const ports = await rpc('tools/call', { name: 'list_port_requests', arguments: {} }, 7)
    expect(JSON.parse(ports.content[0].text)).toEqual([])
    const attempts = await rpc('tools/call', { name: 'list_deployments', arguments: {} }, 8)
    expect(JSON.parse(attempts.content[0].text)).toEqual([])
    const missing = await rpc(
      'tools/call',
      { name: 'get_deployment', arguments: { id: 'missing' } },
      9,
    )
    expect(missing.isError).toBe(true)
  } finally {
    proc.stdin.end()
    await exited
  }
})

test('agent workspace handles progress, follow-ups and an interrupted turn without any provider', async ({
  workspace,
  page,
}) => {
  const seen: string[] = []
  const port = await mockAgent(page, workspace.base)
  await page.route('**/api/projects/*/runtime', (route) => {
    const id = route.request().url().split('/').at(-2)
    return route.fulfill({
      json: {
        state: 'active',
        network: true,
        alwaysOn: false,
        url: `http://${id}.localhost:${port}/`,
      },
    })
  })
  await page.route('**/api/projects/*/agent', async (route) => {
    const { revision, prompt } = route.request().postDataJSON()
    seen.push(prompt)
    const events =
      revision === 1
        ? [
            { activity: 'Writing index.html' },
            { message: 'Ready.' },
            {
              project: {
                id: route.request().url().split('/').at(-2),
                title: 'Hello',
                description: 'Hello',
                starter: 'blank',
                revision: 2,
              },
              app: {
                ready: true,
                history: [
                  { role: 'user', content: prompt },
                  { role: 'assistant', content: 'Ready.' },
                ],
              },
            },
          ]
        : [{ error: 'Connection interrupted.' }]
    await route.fulfill({
      contentType: 'application/x-ndjson',
      body: events.map((e) => JSON.stringify(e) + '\n').join(''),
    })
  })
  await page.route(`http://*.localhost:${port}/**`, (route) =>
    route.fulfill({ contentType: 'text/html', body: '<button>Working</button>' }),
  )
  await page.goto(workspace.base)
  await page.getByLabel('App idea').fill('Hello')
  await page.getByRole('button', { name: 'Build app' }).click()
  await expect(page.frameLocator('iframe').getByRole('button')).toBeVisible()
  await expect(page.locator('iframe')).toHaveAttribute('sandbox', /allow-scripts allow-same-origin/)
  await page.getByRole('button', { name: /Activity/ }).click()
  await expect(page.getByText('Writing index.html')).toBeVisible()
  await page.getByRole('button', { name: 'Hide chat' }).click()
  await expect(page.getByLabel('Message Lumi')).toHaveCount(0)
  await page.getByRole('button', { name: 'Chat', exact: true }).click()
  await page.getByLabel('Message Lumi').fill('Change it')
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  await expect(page.getByRole('alert')).toHaveText('Connection interrupted.')
  await expect(page.getByLabel('Message Lumi')).toHaveValue('Change it')
  await expect(page.frameLocator('iframe').getByRole('button')).toBeVisible()
  expect(seen).toEqual(['Hello', 'Change it'])
})
