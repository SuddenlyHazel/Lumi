import { test as base, expect, type Page } from '@playwright/test'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { resolve } from 'node:path'
import { createInterface } from 'node:readline'

export const binary = resolve(process.env.LUMI_BIN ?? '../target/debug/lumi')
export const test = base.extend<{ workspace: { base: string; dir: string } }>({
  workspace: async ({}, use) => {
    const dir = await mkdtemp(resolve(tmpdir(), 'lumi-test-'))
    const server = spawn(binary, ['serve', '--port', '0', '--data-dir', dir], {
      cwd: dir,
      env: { ...process.env, OPENAI_API_KEY: '' },
      stdio: ['ignore', 'pipe', 'inherit'],
    })
    const exited = once(server, 'exit')
    try {
      const line = await createInterface({ input: server.stdout })[Symbol.asyncIterator]().next()
      const base = String(line.value).match(/http:\/\/127\.0\.0\.1:\d+/)?.[0]
      if (!base) throw Error('Lumi failed to start')
      await use({ base, dir })
    } finally {
      server.kill('SIGINT')
      await exited
      await rm(dir, { recursive: true, force: true })
    }
  },
})
export { expect }

// Mock the agent and app responses on the same isolated port as the real preview.
export async function mockAgent(page: Page, base: string) {
  const response = await page.request.get(base + '/api/status')
  const status = await response.json()
  const port = status.frameSrc?.match(/\.localhost:(\d+)/)?.[1] ?? '9090'
  // A host-only build has no proxy or matching frame source. Supply both for
  // the mocked VM while leaving the normal build's policy untouched.
  if (!status.frameSrc) {
    await page.route(base + '/', async (route) => {
      const document = await route.fetch()
      const headers = document.headers()
      headers['content-security-policy'] = headers['content-security-policy'].replace(
        /frame-src [^;]*/,
        "frame-src 'self' http://*.localhost:" + port,
      )
      return route.fulfill({ response: document, headers })
    })
  }
  await page.route('**/api/status', (route) =>
    route.fulfill({
      json: {
        ...status,
        frameSrc: 'http://*.localhost:' + port,
        agent: { ready: true, model: 'Test model' },
      },
    }),
  )
  return port
}
