// One isolated browser and test store per Pi prompt.
const { randomUUID } = require('node:crypto')
const { unlink } = require('node:fs/promises')
const { chromium } = require('playwright')

const origin = 'http://127.0.0.1:8080'
const testId = randomUUID()
// Pi visits the guest directly, bypassing the host's sign-in proxy.
const testUser = { id: 'test-' + testId, name: 'Test user', authenticated: true }
const logs = []
function log(message) {
  logs.push(message.slice(0, 500))
  if (logs.length > 40) logs.shift()
}

async function setup(browser) {
  const context = await browser.newContext({
    serviceWorkers: 'block',
    acceptDownloads: false,
    extraHTTPHeaders: { 'X-Lumi-Test': testId, 'X-Lumi-User-Id': testUser.id },
  })
  await context.route('**/*', (route) => {
    const request = route.request()
    const url = new URL(request.url())
    if (url.origin === origin && url.pathname === '/lumi/auth/me') {
      if (request.method() !== 'GET') return route.fulfill({ status: 405 })
      return route.fulfill({ json: testUser, headers: { 'Cache-Control': 'no-store' } })
    }
    if (url.origin === origin || ['data:', 'blob:', 'about:'].includes(url.protocol))
      return route.continue()
    return route.abort('blockedbyclient')
  })
  await context.routeWebSocket(/.*/, (ws) => {
    if (new URL(ws.url()).origin === 'ws://127.0.0.1:8080') ws.connectToServer()
    else return ws.close()
  })
  const page = await context.newPage()
  page.setDefaultTimeout(5000)
  page.setDefaultNavigationTimeout(12000)
  page.on('console', (msg) => log(msg.type() + ' ' + msg.text()))
  page.on('pageerror', (err) => log('Page error: ' + err.message))
  page.on('requestfailed', (req) => log(req.failure()?.errorText + ' ' + req.url()))
  page.on('response', (res) => {
    if (res.status() >= 400) log('HTTP ' + res.status() + ' ' + res.url())
  })
  return page
}

async function inspect(page) {
  const { width, height } = page.viewportSize()
  const text = await page.locator('body').innerText()
  const controls = await page
    .locator(
      ':is(button, a[href], input, select, textarea, [role], [contenteditable], [tabindex]):visible',
    )
    .evaluateAll((elements) =>
      elements.slice(0, 80).map((el) => {
        const parts = []
        for (let node = el; node;) {
          const root = node.getRootNode()
          if (node.id && root.querySelectorAll('#' + CSS.escape(node.id)).length === 1) {
            parts.unshift('#' + CSS.escape(node.id))
            node = root.host
          } else {
            const siblings = [...(node.parentNode?.children || [])].filter(
              (e) => e.localName === node.localName,
            )
            parts.unshift(
              node.localName +
                (siblings.length > 1 ? ':nth-of-type(' + (siblings.indexOf(node) + 1) + ')' : ''),
            )
            node = node.parentElement || root.host
          }
        }
        const label =
          el.getAttribute('aria-label') || el.placeholder || el.innerText || el.title || ''
        return (
          parts.join(' ') +
          ' ' +
          label.replace(/\s+/g, ' ').slice(0, 100) +
          (el.disabled ? ' [disabled]' : '')
        )
      }),
    )
  return [
    await page.title(),
    page.url(),
    width + 'x' + height,
    text.slice(0, 5000),
    'Controls (selector and label)',
    ...controls,
    'Recent logs',
    ...logs.slice(-6),
  ].join('\n')
}

async function run(page, { action, selector, value }) {
  switch (action) {
    case 'open': {
      const url = new URL(value || '/', origin)
      if (url.origin !== origin || url.protocol !== 'http:')
        throw Error('Open a path within this app.')
      await page.goto(url.href)
      break
    }
    case 'reload':
      await page.reload()
      break
    case 'click':
      await page.locator(selector).click()
      break
    case 'fill':
      await page.locator(selector).fill(value)
      break
    case 'press':
      await page.locator(selector).press(value)
      break
    case 'select':
      await page.locator(selector).selectOption(value)
      break
    case 'resize': {
      const size = /^(\d+)\s*x\s*(\d+)$/i.exec(value)
      if (!size || !size.slice(1).every((n) => +n > 0 && +n <= 4096))
        throw Error('Use WIDTHxHEIGHT up to 4096 per side.')
      await page.setViewportSize({ width: +size[1], height: +size[2] })
      break
    }
    case 'screenshot': {
      const png = await page.screenshot({ animations: 'disabled' })
      if (png.length > 4 * 1024 * 1024)
        throw Error('Screenshot exceeds 4 MiB. Resize to a smaller viewport.')
      return { text: 'Current viewport of ' + page.url(), image: png.toString('base64') }
    }
    case 'logs':
      return { text: logs.join('\n') || 'No browser messages.' }
    case 'inspect':
      break
    default:
      throw Error('Unknown browser action.')
  }
  // Give form handlers, storage promises and framework renders a chance to
  // finish before observing the updated DOM. Polling apps need not go idle.
  await page
    .evaluate(
      () =>
        new Promise((resolve) => {
          setTimeout(resolve, 250)
          requestAnimationFrame(() => requestAnimationFrame(() => resolve()))
        }),
    )
    .catch(() => {})
  return { text: await inspect(page) }
}

let browser, page

exports.run = async (request) => {
  browser ??= await chromium.launch({
    args: ['--proxy-server=http://127.0.0.1:9', '--proxy-bypass-list=<-loopback>;127.0.0.1:8080'],
  })
  if (!page) {
    page = await setup(browser)
    if (request.action !== 'open') await page.goto(origin)
  }
  return run(page, request)
}

exports.close = async () => {
  await browser?.close()
  await unlink('/tmp/lumi-browser/' + testId + '.sqlite3').catch(() => {})
}
