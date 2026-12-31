import { expect, mockAgent, test } from './workspace'

test('appearance follows the system or the saved choice across tabs', async ({
  workspace,
  page,
  context,
}) => {
  const theme = page.getByRole('combobox', { name: 'Appearance' })
  const root = page.locator('html')
  await page.emulateMedia({ colorScheme: 'light' })
  await page.goto(workspace.base)
  await expect(theme).toHaveValue('system')
  await expect(root).toHaveCSS('color-scheme', 'light')
  const light = await root.evaluate((el) => getComputedStyle(el).backgroundColor)
  await page.emulateMedia({ colorScheme: 'dark' })
  await expect(root).toHaveCSS('color-scheme', 'dark')
  await expect(root).not.toHaveCSS('background-color', light)

  await theme.selectOption('light')
  await expect(root).toHaveCSS('background-color', light)
  await page.reload()
  await expect(theme).toHaveValue('light')
  await expect(root).toHaveCSS('color-scheme', 'light')

  await page.getByRole('button', { name: /Home energy/ }).click()
  await page.getByLabel('App name').fill('Kitchen')
  const other = await context.newPage()
  await other.goto(workspace.base)
  await other.getByRole('combobox', { name: 'Appearance' }).selectOption('dark')
  await expect(theme).toHaveValue('dark')
  await page.emulateMedia({ colorScheme: 'light' })
  await expect(root).toHaveCSS('color-scheme', 'dark')
  await theme.selectOption('system')
  await expect(root).toHaveCSS('color-scheme', 'light')
  await expect(other.getByRole('combobox', { name: 'Appearance' })).toHaveValue('system')
  await expect(page.getByLabel('App name')).toHaveValue('Kitchen')
})

test('switching appearance on mobile keeps the running app and unsent message', async ({
  workspace,
  page,
  request,
}) => {
  const response = await request.post(workspace.base + '/api/projects', {
    data: { title: 'Tasks', description: '', starter: 'blank' },
  })
  const { id } = await response.json()
  const port = await mockAgent(page, workspace.base)
  const url = `http://${id}.localhost:${port}/`
  await page.route('**/api/projects/*/app', (route) =>
    route.fulfill({ json: { ready: true, version: 1, history: [] } }),
  )
  await page.route('**/api/projects/*/runtime', (route) =>
    route.fulfill({ json: { state: 'active', alwaysOn: false, network: true, url } }),
  )
  await page.route(url, (route) =>
    route.fulfill({ contentType: 'text/html', body: '<input aria-label="Task">' }),
  )
  await page.setViewportSize({ width: 360, height: 800 })
  await page.emulateMedia({ colorScheme: 'light' })
  await page.goto(workspace.base)
  const project = page.getByRole('button', { name: /Tasks/ })
  await expect(project).toBeVisible()
  await page.evaluate(() => document.fonts.ready)
  await expect(page.locator('body')).toHaveJSProperty('scrollWidth', 360)
  await project.click()
  const task = page.frameLocator('iframe').getByLabel('Task')
  const message = page.getByLabel('Message Lumi')
  await task.fill('Buy tea')
  await message.fill('Add a due date')
  const theme = page.getByRole('combobox', { name: 'Appearance' })
  await expect(theme).toBeInViewport()
  await theme.selectOption('dark')
  await expect(page.locator('html')).toHaveCSS('color-scheme', 'dark')
  await expect(task).toHaveValue('Buy tea')
  expect(await task.evaluate(() => matchMedia('(prefers-color-scheme: light)').matches)).toBe(true)
  await expect(message).toHaveValue('Add a due date')
})
