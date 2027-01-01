// Keep the real browser, TLS, host routing and OIDC exchange. This test
// exercises the host's app session endpoint without requiring a running VM.
import { chromium, expect, test } from '@playwright/test'
import { execFileSync, spawn } from 'node:child_process'
import { createHash, X509Certificate } from 'node:crypto'
import { once } from 'node:events'
import { mkdtemp, readFile, rm } from 'node:fs/promises'
import { request } from 'node:http'
import { createServer } from 'node:https'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { oidcFixture } from './oidc-fixture'
import { binary } from './workspace'

const studio = 'https://studio.lumi.test'
const suffix = 'apps.lumi.test'

test('hosted sign-in keeps a private link scoped to its owner and app', async () => {
  test.skip(!binary.includes('/debug/'), 'Local OIDC fixture needs debug mode')
  test.setTimeout(90000)
  const dir = await mkdtemp(join(tmpdir(), 'lumi-https-'))
  const oidc = await oidcFixture(dir, studio)
  const key = join(dir, 'key.pem')
  const cert = join(dir, 'cert.pem')
  execFileSync(
    'openssl',
    [
      'req',
      '-x509',
      '-newkey',
      'rsa:2048',
      '-nodes',
      '-days',
      '1',
      '-keyout',
      key,
      '-out',
      cert,
      '-subj',
      '/CN=studio.lumi.test',
      '-addext',
      'subjectAltName=DNS:studio.lumi.test,DNS:*.apps.lumi.test',
    ],
    { stdio: 'ignore' },
  )
  const pem = await readFile(cert)
  const pin = createHash('sha256')
    .update(new X509Certificate(pem).publicKey.export({ type: 'spki', format: 'der' }))
    .digest('base64')
  const proxy = createServer({ key: await readFile(key), cert: pem }, (incoming, output) => {
    // Use the authenticated identity endpoint as the app's landing page.
    const appRoot = incoming.headers.host?.endsWith('.' + suffix) && incoming.url === '/'
    const upstream = request(
      {
        host: '127.0.0.1',
        port: oidc.port,
        path: appRoot ? '/lumi/auth/me' : incoming.url,
        method: incoming.method,
        headers: {
          ...incoming.headers,
          'x-forwarded-proto': 'https',
          'x-forwarded-host': incoming.headers.host,
        },
      },
      (response) => {
        output.writeHead(response.statusCode!, response.headers)
        response.pipe(output)
      },
    )
    upstream.on('error', () => output.destroy())
    incoming.pipe(upstream)
  })
  proxy.listen(0, '127.0.0.1')
  await once(proxy, 'listening')
  const address = proxy.address()
  if (!address || typeof address === 'string') throw Error('Missing TLS port')
  const browser = await chromium.launch({
    args: [
      '--ignore-certificate-errors-spki-list=' + pin,
      '--host-resolver-rules=MAP *.lumi.test 127.0.0.1:' + address.port,
    ],
  })
  const host = spawn(binary, ['serve', '--port', String(oidc.port), '--data-dir', dir], {
    env: {
      ...oidc.env,
      PATH: process.env.PATH,
      HOME: dir,
      LUMI_TRUSTED_PROXIES: '127.0.0.1',
      LUMI_APP_DOMAIN: suffix,
      OPENAI_API_KEY: '',
    },
    cwd: dir,
    stdio: ['ignore', 'pipe', 'inherit'],
  })
  const exit = once(host, 'exit')
  try {
    const first = await createInterface({ input: host.stdout })[Symbol.asyncIterator]().next()
    expect(first.value).toContain(studio)
    const ctx = await browser.newContext()
    const page = await ctx.newPage()
    const direct = await page.request.get('http://127.0.0.1:' + oidc.port + '/api/session', {
      headers: { Host: 'studio.lumi.test' },
    })
    expect(direct.status()).toBe(403)
    expect(direct.headers()['x-trace-id']).toMatch(/^[a-f0-9]{32}$/)
    const backend = 'http://127.0.0.1:' + oidc.port
    for (const [host, protocol] of [
      ['studio.lumi.test', 'http'],
      ['other.lumi.test', 'https'],
      ['wrong.apps.lumi.test', 'https'],
    ]) {
      const response = await page.request.get(backend + '/api/session', {
        headers: { Host: host, 'x-forwarded-proto': protocol },
      })
      expect(response.status()).toBe(403)
    }
    await page.goto(studio + '/auth/login')
    const id = await page.evaluate(async () => {
      const response = await fetch('/api/projects', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ title: 'Private app', description: '', starter: 'blank' }),
      })
      return (await response.json()).id as string
    })
    const app = 'https://' + id + '.' + suffix
    const destination = app + '/lumi/auth/me?report=one%20two'
    await page.goto(destination)
    expect(page.url()).toBe(destination)
    expect(await page.locator('body').innerText()).toContain('Alice')
    expect(await page.evaluate(() => document.cookie)).not.toContain('lumi')
    const cookies = await ctx.cookies()
    expect(
      cookies.some(
        (c) =>
          c.name === '__Host-lumi-session' &&
          c.secure &&
          c.httpOnly &&
          c.domain === 'studio.lumi.test',
      ),
    ).toBe(true)
    const sibling = await page.request.post(backend + '/lumi/storage', {
      headers: { Host: new URL(app).hostname, Origin: studio, 'x-forwarded-proto': 'https' },
    })
    expect(sibling.status()).toBe(403)
    const replay = await page.goto(app + '/lumi/_session?ticket=expired')
    expect(replay?.status()).toBe(401)
    expect(await page.locator('body').innerText()).toContain('Open the app from Lumi')

    // Only the VM and its draft state are simulated. Navigate the real
    // builder iframe so the browser enforces the studio's frame policy.
    const project = studio + '/api/projects/' + id
    await page.route(studio + '/api/status', (route) =>
      route.fulfill({ json: { agent: { ready: true }, frameSrc: 'https://*.' + suffix } }),
    )
    await page.route(project + '/app', (route) =>
      route.fulfill({ json: { ready: true, version: 1, history: [] } }),
    )
    await page.route(project + '/runtime', (route) =>
      route.fulfill({ json: { state: 'active', url: app + '/', network: true, alwaysOn: false } }),
    )
    await page.clock.install()
    await page.goto(studio)
    await page.getByRole('button', { name: /Private app/ }).click()
    const preview = page.frameLocator('iframe[title="App preview"]').locator('body')
    const reload = page.getByRole('button', { name: 'Reload app' })
    const message = page.getByLabel('Message Lumi')
    await expect(preview).toContainText('Alice')
    await message.fill('Unsent question')
    // Expire the server session without the explicit sign-out broadcast.
    // Let the next background poll reach the real authorization middleware.
    await page.evaluate(() => fetch('/auth/logout', { method: 'POST' }))
    await page.route(project + '/runtime', (route) => route.continue(), { times: 1 })
    const expired = page.waitForResponse(
      (response) =>
        response.url() === project + '/runtime' && response.request().method() === 'GET',
    )
    await page.clock.fastForward(15_000)
    expect((await expired).status()).toBe(401)
    await expect(page.getByRole('status').filter({ hasText: 'Your session expired' })).toBeVisible()
    await expect(preview).toContainText('Alice')
    await reload.click()
    await expect(preview).toContainText('Open app in new tab')
    expect(oidc.exchanges).toBe(1)
    const opened = ctx.waitForEvent('page')
    await page.getByRole('link', { name: 'Open app in new tab' }).click()
    const tab = await opened
    await expect(tab.locator('body')).toContainText('Alice')
    await tab.close()
    await reload.click()
    await expect(preview).toContainText('Alice')
    await expect(message).toHaveValue('Unsent question')
    expect(oidc.exchanges).toBe(2)

    await page.evaluate(() => fetch('/auth/logout', { method: 'POST' }))
    await page.goto(destination)
    expect(page.url()).toBe(destination)
    expect(oidc.exchanges).toBe(3)
    oidc.username = 'Bob'
    const other = await browser.newPage()
    const denied = await other.goto(destination)
    expect(denied?.status()).toBe(404)
  } finally {
    await browser.close()
    proxy.close()
    proxy.closeAllConnections()
    host.kill('SIGINT')
    await exit
    oidc.close()
    await rm(dir, { recursive: true, force: true })
  }
})
