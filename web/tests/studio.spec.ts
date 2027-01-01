import type { APIRequestContext, Page } from '@playwright/test'
import { expect, test, mockAgent } from './workspace'

for (const viewport of [
  { width: 1280, height: 720 },
  { width: 390, height: 844 },
]) {
  test(`docked chat keeps tasks accessible and preserves the preview at ${viewport.width}px`, async ({
    workspace,
    page,
    request,
  }) => {
    const created = await request.post(workspace.base + '/api/projects', {
      data: { title: 'Tasks', description: '', starter: 'blank' },
    })
    expect(created.ok()).toBeTruthy()
    const project = await created.json()
    const path = '/api/projects/' + project.id
    const port = await mockAgent(page, workspace.base)
    const origin = `http://${project.id}.localhost:${port}`
    const app = { ready: true, version: 1, history: [{ role: 'assistant', content: 'Ready.' }] }
    await page.route('**' + path + '/app', (route) => route.fulfill({ json: app }))
    await page.route('**' + path + '/runtime', (route) =>
      route.fulfill({
        json: { state: 'active', alwaysOn: false, url: origin + '/', network: true },
      }),
    )
    await page.route('**' + path + '/agent', async (route) => {
      const { revision, prompt } = route.request().postDataJSON()
      const changed = prompt === 'Change the design'
      if (changed) app.version++
      app.history.push(
        { role: 'user', content: prompt },
        { role: 'assistant', content: changed ? 'Design changed.' : 'Explanation only.' },
      )
      const result = { project: { ...project, title: 'My tasks', revision: revision + 1 }, app }
      await route.fulfill({
        contentType: 'application/x-ndjson',
        body: JSON.stringify(result) + '\n',
      })
    })

    // Place the controls where the original chat overlay intercepted pointer events.
    let loads = 0
    await page.route(origin + '/**', (route) =>
      route.fulfill({
        contentType: 'text/html',
        body: `<p>Load ${++loads}</p><output></output>
          <div style="position:fixed; bottom:40px; right:36px">
            <input aria-label="Task name"><button>Save task</button>
          </div>
          <script>
            document.querySelector('button').onclick = () => {
              document.querySelector('output').textContent = document.querySelector('input').value
              document.querySelector('input').value = ''
            }
          </script>`,
      }),
    )
    await page.setViewportSize(viewport)
    await page.goto(workspace.base)
    const button = (name: string) => page.getByRole('button', { name, exact: true })
    await page.getByRole('button', { name: /Tasks/ }).click()
    await expect(button('Hide chat')).toBeVisible()
    await expect(button('Undo')).toBeDisabled()
    await expect(button('Fork')).toBeInViewport()
    await expect(button('Version history')).toBeInViewport()
    await expect(page.getByRole('link', { name: 'Open app in new tab' })).toBeVisible()
    const resize = page.getByRole('separator', { name: 'Resize chat' })
    const before = Number(await resize.getAttribute('aria-valuenow'))
    await resize.press(viewport.width > 720 ? 'ArrowLeft' : 'ArrowUp')
    await expect(resize).toHaveAttribute('aria-valuenow', String(before + 24))
    if (viewport.width > 720) {
      await button('Float chat').click()
      await button('Dock chat').click()
      await expect(resize).toHaveAttribute('aria-valuenow', String(before + 24))
    }
    const frame = page.frameLocator('iframe')
    const input = frame.getByLabel('Task name')
    await input.fill('Buy tea')
    await frame.getByRole('button', { name: 'Save task' }).click()
    await expect(frame.locator('output')).toHaveText('Buy tea')
    await input.fill('Unfinished task')
    await button('Hide chat').click()
    await button('Chat').click()
    await button('Edit brief').click()
    await page.getByLabel('App name').fill('My tasks')
    await button('Save brief').click()
    await expect(page.getByRole('dialog')).toHaveCount(0)
    await expect(page.locator('nav strong')).toHaveText('My tasks')
    await expect(input).toHaveValue('Unfinished task')

    async function ask(prompt: string) {
      await page.getByLabel('Message Lumi').fill(prompt)
      await button('Send').click()
    }
    await ask('What changed?')
    await expect(page.getByText('Explanation only.')).toBeVisible()
    await expect(frame.locator('output')).toHaveText('Buy tea')
    await expect(input).toHaveValue('Unfinished task')
    expect(loads).toBe(1)
    await ask('Change the design')
    await expect(frame.getByText('Load 2')).toBeVisible()
    await expect(button('Undo')).toBeEnabled()
    await expect(input).toHaveValue('')
    await button('Reload app').click()
    await expect(frame.getByText('Load 3')).toBeVisible()
    await expect(page.locator('body')).toHaveJSProperty('scrollWidth', viewport.width)
  })
}

async function beginLiveEdit(page: Page, request: APIRequestContext, base: string) {
  const created = await request.post(base + '/api/projects', {
    data: { title: 'Weather', description: '', starter: 'blank' },
  })
  const project = await created.json()
  const api = '/api/projects/' + project.id
  const port = await mockAgent(page, base)
  const url = `http://${project.id}.localhost:${port}/`
  const app = { ready: true, version: 2, history: [{ role: 'assistant', content: 'Ready.' }] }
  await page.route('**' + api + '/app', (route) => route.fulfill({ json: app }))
  await page.route('**' + api + '/runtime', (route) =>
    route.fulfill({ json: { state: 'active', network: true, alwaysOn: false, url } }),
  )
  let loads = 0
  await page.route(url + '**', (route) =>
    route.fulfill({ contentType: 'text/html', body: '<h1>Weather ' + ++loads + '</h1>' }),
  )
  await page.goto(base)
  const button = (name: string) => page.getByRole('button', { name, exact: true })
  await page.getByRole('button', { name: /Weather/ }).click()
  const preview = page.frameLocator('iframe').getByRole('heading')
  await expect(preview).toHaveText('Weather 1')

  // Playwright's fulfill() buffers an entire response. Hold the last line of
  // this one agent stream until we observe a reload on the original origin.
  await page.evaluate((path) => {
    const original = window.fetch
    window.fetch = async (input, init) => {
      if (input !== path) return original(input, init)
      window.fetch = original
      const body = new ReadableStream({
        start(controller) {
          const write = (line: string) => controller.enqueue(new TextEncoder().encode(line + '\n'))
          write('{"refresh":true}')
          write(JSON.stringify({ message: 'Checking **Celsius** units' }))
          init?.signal?.addEventListener('abort', () => controller.error(init.signal?.reason))
          window.addEventListener(
            'finish-edit',
            (event) => {
              write((event as CustomEvent<string>).detail)
              controller.close()
            },
            { once: true },
          )
        },
      })
      return new Response(body, { headers: { 'Content-Type': 'application/x-ndjson' } })
    }
  }, api + '/agent')
  await page.getByLabel('Message Lumi').fill('Change the units')
  await button('Send').click()
  await expect(preview).toHaveText('Weather 2')
  await expect(page.locator('iframe')).toHaveAttribute('src', url)
  for (const label of ['Fork', 'Undo', 'Version history'])
    await expect(button(label)).toBeDisabled()
  return { app, project, api, url, preview, button, loads: () => loads }
}

test('chat renders Markdown during a turn and in saved replies without loading untrusted HTML', async ({
  workspace,
  page,
  request,
}) => {
  const { project, app } = await beginLiveEdit(page, request, workspace.base)
  const chat = page.getByRole('log')
  await expect(chat.locator('strong')).toHaveText('Celsius')
  const content = [
    '## Changes',
    '- Added *weather* and `units`',
    '- [Guide](https://example.org/guide)',
    '',
    '| Unit | Value |',
    '| --- | --- |',
    '| C | 20 |',
    '',
    '```js',
    'const tag = "<b>"',
    '```',
    '<img src="/unwanted"> ![chart](https://example.org/chart.png)',
    '[unsafe](javascript:alert(1))',
  ].join('\n')
  app.history.push({ role: 'user', content: '**literal**' }, { role: 'assistant', content })
  await page.evaluate(
    (detail) => {
      window.dispatchEvent(new CustomEvent('finish-edit', { detail }))
    },
    JSON.stringify({ project: { ...project, revision: project.revision + 1 }, app }),
  )
  await expect(chat.getByRole('heading')).toHaveText('Changes')
  await expect(chat.getByText('**literal**')).toBeVisible()
  await expect(chat.locator('li em')).toHaveText('weather')
  await expect(chat.locator('li code')).toHaveText('units')
  await expect(chat.locator('td')).toHaveText(['C', '20'])
  await expect(chat.locator('pre code')).toHaveText('const tag = "<b>"')
  await expect(chat.locator('img, b')).toHaveCount(0)
  await expect(chat.getByRole('link')).toHaveText('Guide')
  await expect(chat.getByRole('link')).toHaveAttribute('rel', 'noopener noreferrer')
})

test('an edit refreshes the current app before the reply finishes and exposes a startup warning', async ({
  workspace,
  page,
  request,
}) => {
  const { project, app, button } = await beginLiveEdit(page, request, workspace.base)
  const result = {
    project: { ...project, revision: project.revision + 1 },
    app: { ...app, version: 3 },
    warning: 'The app could not start.',
  }
  await page.evaluate((detail) => {
    window.dispatchEvent(new CustomEvent('finish-edit', { detail }))
  }, JSON.stringify(result))
  await expect(page.getByRole('alert')).toContainText(result.warning)
  await expect(button('Undo')).toBeEnabled()
  await expect(button('Fork')).toBeEnabled()
})

for (const saved of [false, true]) {
  test(`Stop waits for an edit to ${saved ? 'finish saving' : 'roll back'} before refreshing`, async ({
    workspace,
    page,
    request,
  }) => {
    const { project, app, api, url, preview, button, loads } = await beginLiveEdit(
      page,
      request,
      workspace.base,
    )
    const atPoll: number[] = []
    await page.route('**' + api + '/runtime', async (route) => {
      atPoll.push(loads())
      const editing = atPoll.length < 3
      if (saved && atPoll.length === 3) {
        // The server committed the edit after the client disconnected.
        const update = await request.put(workspace.base + '/api/projects', { data: project })
        expect(update.ok()).toBe(true)
        app.version++
        app.history.push(
          { role: 'user', content: 'Change the units' },
          { role: 'assistant', content: 'Changed to Celsius.' },
        )
      }
      await route.fulfill({
        json: { state: 'active', network: true, alwaysOn: false, url, editing },
      })
    })
    await button('Stop').click()
    await expect(preview).toHaveText('Weather 3')
    expect(atPoll.slice(0, 3)).toEqual([2, 2, 2])
    const prompt = page.getByLabel('Message Lumi')
    await expect(prompt).toBeEnabled()
    if (saved) {
      await expect(page.getByRole('log')).toContainText('Changed to Celsius.')
      await expect(page.getByText('Change the units', { exact: true })).toHaveCount(1)
      await expect(prompt).toHaveValue('')
      await expect(page.getByText('Version 3', { exact: true })).toBeVisible()
    } else {
      await expect(page.getByRole('alert')).toHaveText('Stopped. Your message is ready to edit.')
      await expect(prompt).toHaveValue('Change the units')
      await expect(page.getByText('Version 2', { exact: true })).toBeVisible()
    }
    await expect(button('Undo')).toBeEnabled()
  })
}

test('Undo creates a new version and Fork opens an independent project on mobile', async ({
  workspace,
  page,
  request,
}) => {
  await page.setViewportSize({ width: 360, height: 800 })
  const projects = workspace.base + '/api/projects'
  const create = async (title: string) => {
    const response = await request.post(projects, {
      data: { title, description: '', starter: 'blank' },
    })
    expect(response.ok()).toBeTruthy()
    return response.json()
  }
  const original = await create('Notebook')
  const port = await mockAgent(page, workspace.base)
  const source = projects + '/' + original.id
  const app = { ready: true, version: 2, history: [{ role: 'assistant', content: 'Notes added.' }] }
  const fork = { ready: true, version: 1, history: [] }
  const origin = (id: string) => `http://${id}.localhost:${port}/`
  await page.route(projects + '/*/app', (route) =>
    route.fulfill({ json: route.request().url() === source + '/app' ? app : fork }),
  )
  await page.route(projects + '/*/runtime', (route) => {
    const id = route.request().url().split('/').at(-2)!
    return route.fulfill({
      json: { state: 'active', network: true, alwaysOn: false, url: origin(id) },
    })
  })
  await page.route(`http://*.localhost:${port}/**`, (route) =>
    route.fulfill({
      contentType: 'text/html',
      body:
        '<h1>' +
        (route.request().url() === origin(original.id)
          ? 'Source ' + app.version
          : 'Independent copy') +
        '</h1>',
    }),
  )
  const actions: unknown[] = []
  await page.route(source + '/undo', (route) => {
    actions.push(['undo', route.request().method(), route.request().postDataJSON()])
    app.version++
    return route.fulfill({
      json: { project: { ...original, revision: original.revision + 1 }, app },
    })
  })
  let forkId = ''
  await page.route(source + '/fork', async (route) => {
    actions.push(['fork', route.request().method(), route.request().postDataJSON()])
    const project = await create('Experiment')
    forkId = project.id
    return route.fulfill({ json: { project, app: fork } })
  })
  await page.route(
    source + '/fork',
    (route) => route.fulfill({ status: 409, body: 'Another edit is in progress.' }),
    { times: 1 },
  )
  await page.goto(workspace.base)
  const button = (name: string) => page.getByRole('button', { name, exact: true })
  const heading = page.frameLocator('iframe').getByRole('heading')
  const prompt = page.getByLabel('Message Lumi')
  await page.getByRole('button', { name: /Notebook/ }).click()
  await expect(heading).toHaveText('Source 2')
  await prompt.fill('Unsent idea')
  await button('Undo').click()
  await expect(heading).toHaveText('Source 3')
  await expect(prompt).toHaveValue('Unsent idea')
  await expect(page.getByText('Notes added.')).toBeVisible()
  await expect(page.locator('iframe')).toHaveAttribute('src', origin(original.id))

  await button('Fork').click()
  await expect(page.getByRole('alert')).toHaveText('Another edit is in progress.')
  await expect(heading).toHaveText('Source 3')
  await expect(prompt).toHaveValue('Unsent idea')
  await button('Fork').click()
  await expect(heading).toHaveText('Independent copy')
  await expect(page.locator('iframe')).toHaveAttribute('src', origin(forkId))
  await expect(page.getByText('Notes added.')).toHaveCount(0)
  await expect(prompt).not.toHaveValue('Unsent idea')
  await expect(button('Undo')).toBeDisabled()
  expect(actions).toEqual([
    ['undo', 'POST', { revision: original.revision }],
    ['fork', 'POST', { revision: original.revision + 1 }],
  ])
  await button('My workspace').click()
  await expect(page.getByRole('button', { name: /Experiment/ })).toBeVisible()
  await page.getByRole('button', { name: /Notebook/ }).click()
  await expect(heading).toHaveText('Source 3')
  await expect(page.getByText('Notes added.')).toBeVisible()
})

test('server controls and code history keep app changes separate from project revisions', async ({
  workspace,
  page,
  request,
}) => {
  const response = await request.post(workspace.base + '/api/projects', {
    data: { title: 'Reading list', description: '', starter: 'blank' },
  })
  const project = await response.json()
  const api = '**/api/projects/' + project.id
  const port = await mockAgent(page, workspace.base)
  const url = `http://${project.id}.localhost:${port}/`
  const app = {
    ready: true,
    version: 2,
    history: [{ role: 'assistant', content: 'I added your reading list.' }],
  }
  const calls: string[] = []
  const state = { state: 'active', alwaysOn: false, network: false, url }
  await page.route(api + '/app', (route) => route.fulfill({ json: app }))
  await page.route(api + '/runtime', (route) => {
    const action = route.request().postDataJSON()?.action
    if (action) calls.push(action)
    if (action === 'suspend') state.state = 'suspended'
    if (action === 'start') state.state = 'active'
    if (action === 'always-on') state.alwaysOn = true
    if (action === 'network-on') state.network = true
    return route.fulfill({ json: state })
  })
  await page.route(url + '**', (route) =>
    route.fulfill({ contentType: 'text/html', body: '<h1>My books</h1>' }),
  )
  await page.route(api + '/versions', (route) =>
    route.fulfill({
      json: [
        {
          version: 2,
          created: 1234567800,
          summary: 'Save books between visits',
          commit: 'a'.repeat(40),
        },
        {
          version: 1,
          created: 1234567700,
          summary: 'First reading list',
          commit: 'b'.repeat(40),
        },
      ],
    }),
  )
  const reads: string[] = []
  await page.route(api + '/versions/*', (route) => {
    reads.push(new URL(route.request().url()).pathname)
    return route.fulfill({
      json: { version: 1, files: ['index.html', 'app.js'], diff: '-hello\n+reading list' },
    })
  })
  let restored: number | undefined
  await page.route(api + '/versions/1/restore', (route) => {
    restored = route.request().postDataJSON().revision
    return route.fulfill({
      json: {
        project: { ...project, revision: project.revision + 1 },
        app: { ...app, version: 3 },
      },
    })
  })
  await page.goto(workspace.base)
  const button = (name: string) => page.getByRole('button', { name, exact: true })
  // Inspect a sleeping project from My drafts, without opening its live app.
  await button('Version history').click()
  const first = page.getByRole('button', { name: /First reading list/ })
  await expect(first).toBeVisible()
  expect(reads).toEqual([])
  await first.click()
  await expect(page.getByLabel('Code changes')).toContainText('+reading list')
  expect(reads).toEqual(['/api/projects/' + project.id + '/versions/1'])
  await page.getByText('2 files changed').click()
  await expect(page.getByRole('dialog').getByRole('listitem')).toHaveText(['index.html', 'app.js'])
  await expect(button('Restore version 1')).toHaveCount(0)
  expect(calls).toEqual([])
  await button('Close').click()
  await page.getByRole('button', { name: /Reading list/ }).click()
  await expect(page.getByText('Version 2', { exact: true })).toBeVisible()
  await button('Version history').click()
  await first.click()
  await button('Restore version 1').click()
  await expect(page.getByText('Version 3', { exact: true })).toBeVisible()
  expect(restored).toBe(project.revision)
  await page.getByRole('button', { name: /App server/ }).click()
  await button('Suspend').click()
  await expect(page.locator('iframe')).toHaveCount(0)
  await button('Resume').click()
  await expect(page.locator('iframe')).toHaveAttribute('src', url)
  await page.getByRole('switch', { name: 'Network access' }).click()
  await expect(page.getByRole('switch', { name: 'Network access' })).toBeChecked()
  await page.getByRole('switch', { name: 'Keep running when idle' }).click()
  await expect(page.getByRole('switch', { name: 'Keep running when idle' })).toBeChecked()
  expect(calls).toEqual(['start', 'suspend', 'start', 'network-on', 'always-on'])
  await button('Close').click()
  await expect(page.getByText('Version 3', { exact: true })).toBeVisible()
})

test('saved changes are readable without a VM and a failed read can be retried', async ({
  page,
  workspace,
  request,
}) => {
  const project = await request.post(workspace.base + '/api/projects', {
    data: { title: 'Offline notes', description: '', starter: 'blank' },
  })
  const { id } = await project.json()
  const api = '**/api/projects/' + id
  await page.route('**/api/status', (route) =>
    route.fulfill({ json: { agent: { ready: false }, vm: null, frameSrc: '' } }),
  )
  await page.route(api + '/app', (route) =>
    route.fulfill({ json: { ready: true, version: 2, history: [] } }),
  )
  await page.route('**/api/preview/' + id + '/index.html', (route) =>
    route.fulfill({ contentType: 'text/html', body: '<h1>Saved notes</h1>' }),
  )
  await page.route(api + '/versions', (route) =>
    route.fulfill({
      json: [
        { version: 2, created: 200, summary: 'Notes list', commit: 'a'.repeat(40) },
        { version: 1, created: 100, summary: 'Add icon', commit: 'b'.repeat(40) },
      ],
    }),
  )
  let reads = 0
  await page.route(api + '/versions/1', (route) => {
    if (++reads === 1)
      return route.fulfill({
        status: 503,
        body: 'The saved code is unavailable. Please try again.',
        headers: { 'X-Trace-Id': 'abcde123'.repeat(4) },
      })
    return route.fulfill({
      json: { version: 1, files: ['assets/icon.png'], diff: 'Binary files differ' },
    })
  })
  await page.goto(workspace.base)
  await page.getByRole('button', { name: /Offline notes/ }).click()
  await page.getByRole('button', { name: 'Open builder' }).click()
  const preview = page.frameLocator('iframe[title="App preview"]')
  await expect(preview.getByRole('heading')).toHaveText('Saved notes')
  await page.getByRole('button', { name: 'Version history' }).click()
  const dialog = page.getByRole('dialog')
  await dialog.getByRole('button', { name: /Add icon/ }).click()
  await expect(dialog.getByRole('alert')).toContainText('saved code is unavailable')
  await expect(dialog.getByRole('button', { name: 'Copy error ID' })).toBeVisible()
  await dialog.getByRole('button', { name: 'Try again' }).click()
  await expect(dialog.getByRole('alert')).toHaveCount(0)
  await expect(dialog.getByLabel('Code changes')).toContainText('Binary files differ')
  await expect(dialog.getByText('1 file changed')).toBeVisible()
  await expect(dialog.getByRole('button', { name: /Restore/ })).toHaveCount(0)
  await dialog.getByRole('button', { name: 'Back to versions' }).click()
  await expect(dialog.getByRole('button', { name: /Notes list/ })).toBeVisible()
  expect(reads).toBe(2)

  // Returning to the list should cancel an in-progress disk read in the browser.
  const path = '/api/projects/' + id + '/versions/2'
  await page.route('**' + path, () => {})
  const cancelled = page.waitForEvent('requestfailed', (r) => r.url().endsWith(path))
  await dialog.getByRole('button', { name: /Notes list/ }).click()
  await expect(dialog.getByRole('status')).toHaveText('Loading changes…')
  await dialog.getByRole('button', { name: 'Back to versions' }).click()
  await cancelled
  await expect(dialog.getByRole('button', { name: /Notes list/ })).toBeVisible()
  await expect(dialog.getByRole('alert')).toHaveCount(0)
})

test('a live preview cannot run on the workspace origin', async ({ page, request, workspace }) => {
  const response = await request.post(workspace.base + '/api/projects', {
    data: { title: 'Unsafe address', description: '', starter: 'blank' },
  })
  const { id } = await response.json()
  await mockAgent(page, workspace.base)
  await page.route('**/api/projects/' + id + '/app', (route) =>
    route.fulfill({ json: { ready: true, version: 1, history: [] } }),
  )
  await page.route('**/api/projects/' + id + '/runtime', (route) =>
    route.fulfill({
      json: { state: 'active', alwaysOn: false, network: true, url: workspace.base + '/' },
    }),
  )
  await page.goto(workspace.base)
  await page.getByRole('button', { name: /Unsafe address/ }).click()
  await expect(page.getByRole('alert')).toContainText('own address')
  await expect(page.locator('iframe')).toHaveCount(0)
})
