import { test as base, expect } from '@playwright/test'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { oidcFixture } from './oidc-fixture'
import { binary } from './workspace'

type Issuer = Awaited<ReturnType<typeof oidcFixture>>
const test = base.extend<{ auth: Issuer & { dir: string } }>({
  auth: async ({}, use) => {
    const dir = await mkdtemp(join(tmpdir(), 'lumi-login-'))
    const oidc = await oidcFixture(dir)
    const child = spawn(binary, ['serve', '--port', String(oidc.port), '--data-dir', dir], {
      cwd: dir,
      env: { ...oidc.env, PATH: process.env.PATH, HOME: dir, OPENAI_API_KEY: '' },
      stdio: ['ignore', 'pipe', 'inherit'],
    })
    const exit = once(child, 'exit')
    try {
      const lines = createInterface({ input: child.stdout })
      const first = await lines[Symbol.asyncIterator]().next()
      expect(first.value).toContain(oidc.base)
      await use(Object.assign(oidc, { dir }))
    } finally {
      child.kill('SIGINT')
      await exit
      oidc.close()
      await rm(dir, { recursive: true, force: true })
    }
  },
})

test.skip(!binary.includes('/debug/'), 'Only debug builds allow a loopback HTTP issuer')

test('sign-in uses a unique browser-bound request and rejects failed or replayed callbacks', async ({
  auth,
  request,
  page,
}) => {
  const { base } = auth
  const session = async () => (await request.get(base + '/api/session')).json()
  expect(await session()).toMatchObject({ enabled: true, user: null })
  for (const path of ['/api/projects', '/api/usage']) {
    expect((await request.get(base + path)).status()).toBe(401)
  }
  for (const failure of ['denied', 'state', 'nonce'] as const) {
    auth.failure = failure
    await request.get(base + '/auth/login')
    expect((await session()).user).toBeNull()
    expect(auth.exchanges).toBe(failure === 'nonce' ? 1 : 0)
  }

  auth.failure = null
  const login = await request.get(base + '/auth/login', { maxRedirects: 0 })
  const grant = await request.get(login.headers().location, { maxRedirects: 0 })
  const callback = grant.headers().location
  // A different browser has no pending login, even with a complete callback URL.
  await page.request.get(callback)
  expect((await (await page.request.get(base + '/api/session')).json()).user).toBeNull()
  expect(auth.exchanges).toBe(1)
  await request.get(callback, {
    headers: {
      'Sec-Fetch-Site': 'cross-site',
      'Sec-Fetch-Dest': 'document',
      'Sec-Fetch-Mode': 'navigate',
    },
    maxRedirects: 0,
  })
  expect((await session()).user.name).toBe('Alice')
  expect(auth.exchanges).toBe(2)
  const foreign = await request.post(base + '/auth/logout', {
    headers: { Origin: 'https://unrelated.invalid' },
  })
  expect(foreign.status()).toBe(403)
  expect((await session()).user.name).toBe('Alice')
  await request.post(base + '/auth/logout', { headers: { Origin: base } })
  await request.get(callback)
  expect((await session()).user).toBeNull()
  expect(auth.exchanges).toBe(2)
})

test('the studio keeps projects and AI usage private to each signed-in user', async ({
  auth,
  page,
  request,
}) => {
  const { base } = auth
  await page.goto(base)
  const signIn = page.getByRole('link', { name: 'Sign in', exact: true })
  await signIn.click()
  await expect(page.getByLabel('App idea')).toBeVisible()
  const alice = page.request
  const session = await (await alice.get(base + '/api/session')).json()
  expect(session.user.name).toBe('Alice')
  expect(JSON.stringify(session)).not.toMatch(
    /test-access-token|shared@example.invalid|subject-Alice/,
  )
  const response = await alice.post(base + '/api/projects', {
    data: { title: 'My groceries', description: '', starter: 'blank' },
  })
  expect(response.ok()).toBe(true)
  const project = await response.json()
  const { DatabaseSync } = await import('node:sqlite')
  const db = new DatabaseSync(join(auth.dir, 'lumi.sqlite3'))
  try {
    db.prepare(
      `INSERT INTO model_usage
      (user_id, project, model, response_id, input_tokens, cached_tokens, cache_write_tokens,
       output_tokens, reasoning_tokens, estimated_usd)
      VALUES (?, ?, 'test-model', 'test-response', 500, 200, 0, 50, 5, 0.03)`,
    ).run(session.user.id, project.id)
  } finally {
    db.close()
  }
  const usage = await (await alice.get(base + '/api/usage')).json()
  expect(usage.allTime).toMatchObject({ requests: 1, totalTokens: 550, estimatedUsd: 0.03 })
  expect(usage.projects).toMatchObject([{ title: 'My groceries' }])
  await page.getByRole('button', { name: 'Usage', exact: true }).click()
  const panel = page.getByRole('dialog', { name: 'Your AI usage' })
  await panel.getByRole('button', { name: 'All time' }).click()
  await expect(panel.locator('dd')).toHaveText(['$0.03', '1', '550'])
  await expect(panel.getByRole('listitem')).toContainText('My groceries')
  await panel.getByRole('button', { name: 'Close' }).click()

  // Both accounts have the same email claim. Their immutable subjects differ.
  auth.username = 'Bob'
  await request.get(base + '/auth/login')
  const bob = await (await request.get(base + '/api/session')).json()
  expect(bob.user.name).toBe('Bob')
  expect(bob.user.id).not.toBe(session.user.id)
  expect(await (await request.get(base + '/api/projects')).json()).toEqual([])
  expect(await (await request.get(base + '/api/usage')).json()).toMatchObject({
    allTime: { requests: 0 },
    projects: [],
  })
  const id = project.id
  for (const path of [
    '/api/projects/' + id + '/app',
    '/api/projects/' + id + '/runtime',
    '/api/projects/' + id + '/services',
    '/api/projects/' + id + '/services?published=true',
    '/api/projects/' + id + '/versions',
    '/api/projects/' + id + '/versions/1',
    '/api/preview/' + id + '/index.html',
    '/auth/app/' + id,
  ]) {
    expect((await request.get(base + path, { maxRedirects: 0 })).status(), path).toBe(404)
  }
  const { vm } = await (await request.get(base + '/api/status')).json()
  for (const action of vm
    ? ['runtime', 'services', 'services?published=true', 'agent', 'versions/1/restore']
    : []) {
    const attempt = await request.post(base + '/api/projects/' + id + '/' + action, {
      data: { revision: 1, prompt: 'Read the app', action: 'stop' },
    })
    expect(attempt.status()).toBe(404)
  }
  const change = await request.put(base + '/api/projects', { data: { ...project, title: 'Other' } })
  expect(change.status()).toBe(404)
  expect(await (await alice.get(base + '/api/projects')).json()).toEqual([project])
  await page.getByRole('button', { name: /Alice/ }).click()
  await expect(page.getByText('Signed in as Alice.', { exact: true })).toBeVisible()
  await expect(page.getByRole('dialog')).toContainText(
    'You’ll stay signed in to your identity provider.',
  )
  await page.getByRole('button', { name: 'Sign out' }).click()
  await expect(signIn).toBeVisible()
  expect((await alice.get(base + '/api/usage')).status()).toBe(401)
})

test('an app receives only its own identity and loses access on sign-out', async ({
  auth,
  page,
  request,
}) => {
  const { base, port } = auth
  await page.goto(base + '/auth/login')
  const alice = page.request
  const session = await (await alice.get(base + '/api/session')).json()
  const { vm } = await (await alice.get(base + '/api/status')).json()
  test.skip(!vm, 'This build does not include the app proxy')
  const app = await page.context().newPage()
  const identities = new Set<string>()
  for (const title of ['Recipes', 'Shopping']) {
    const project = await (
      await alice.post(base + '/api/projects', {
        data: { title, description: '', starter: 'blank' },
      })
    ).json()
    const origin = 'http://' + project.id + '.localhost:' + port
    expect((await alice.get(origin + '/lumi/auth/me')).status()).toBe(401)
    const launch = async () => {
      const response = await alice.get(base + '/auth/app/' + project.id, { maxRedirects: 0 })
      expect(response.status()).toBe(303)
      const ticket = new URL(response.headers().location)
      expect(ticket.origin).toBe(origin)
      expect(ticket.pathname).toBe('/lumi/_session')
      expect(ticket.searchParams.get('ticket')).toBeTruthy()
      return ticket.href
    }
    const ticket = await launch()
    // Keep this test independent of KVM. A manual redirect lets Chromium store
    // the app cookie without following the ticket to the real app server.
    await app.route(origin + '/', (route) =>
      route.fulfill({ contentType: 'text/html', body: '<main>App</main>' }),
    )
    await app.goto(origin + '/')
    const redirect = await app.evaluate(
      async (url) => (await fetch(url, { redirect: 'manual' })).type,
      ticket,
    )
    expect(redirect).toBe('opaqueredirect')
    const identity = await app.evaluate(async () => (await fetch('/lumi/auth/me')).json())
    expect(identity).toEqual({ id: expect.any(String), name: 'Alice', authenticated: true })
    expect(identity.id).not.toBe(session.user.id)
    identities.add(identity.id)
    expect(await app.evaluate(() => document.cookie)).toBe('')
    // A copied ticket cannot open a second session.
    const replay = await request.get(ticket, { maxRedirects: 0 })
    expect(replay.status()).toBeGreaterThanOrEqual(400)
    expect((await request.get(origin + '/lumi/auth/me')).status()).toBe(401)
    const redeemed = await request.get(await launch(), { maxRedirects: 0 })
    expect(redeemed.status()).toBe(303)
    expect(redeemed.headers().location).toBe('/')
  }
  expect(identities.size).toBe(2)
  await alice.post(base + '/auth/logout', { headers: { Origin: base } })
  expect((await alice.get(base + '/api/projects')).status()).toBe(401)
  expect(await app.evaluate(async () => (await fetch('/lumi/auth/me')).status)).toBe(401)
})
