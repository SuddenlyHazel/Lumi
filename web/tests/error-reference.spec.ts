import { expect, mockAgent, test } from './workspace'

test('a failed turn and a server action each have their own copyable error ID', async ({
  page,
  workspace,
  context,
}) => {
  const chatId = '0123456789abcdef0123456789abcdef'
  const serverId = 'abcdef0123456789abcdef0123456789'
  await context.grantPermissions(['clipboard-read', 'clipboard-write'])
  await mockAgent(page, workspace.base)
  let attempt = 0
  await page.route('**/api/projects/*/agent', (route) =>
    route.fulfill({
      headers: { 'X-Trace-Id': attempt++ === 0 ? chatId : 'invalid' },
      contentType: 'application/x-ndjson',
      body: '{"error":"Connection interrupted."}\n',
    }),
  )
  await page.route('**/api/projects/*/runtime', (route) =>
    route.fulfill({
      status: 409,
      headers: { 'X-Trace-Id': serverId },
      body: 'Could not start the app.',
    }),
  )
  await page.goto(workspace.base)
  const button = (name: string | RegExp) => page.getByRole('button', { name })
  await page.getByLabel('App idea').fill('Kitchen readings')
  await button('Build app').click()
  await expect(page.getByRole('alert')).toHaveText('Connection interrupted.')
  await button('Copy error ID').click()
  await expect(button('Error ID copied')).toBeVisible()
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(chatId)
  await button('Send').click()
  await expect(button('Send')).toBeEnabled()
  await expect(button(/error ID/i)).toHaveCount(0)

  await button(/App server/).click()
  await button('Start').click()
  const dialog = page.getByRole('dialog')
  await expect(dialog.getByRole('alert')).toHaveText('Could not start the app.')
  await dialog.getByRole('button', { name: 'Copy error ID' }).click()
  await expect(dialog.getByRole('button', { name: 'Error ID copied' })).toBeVisible()
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(serverId)
})
