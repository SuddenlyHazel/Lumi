// Real Pi sessions, Git, HTTP serving and KVM with local OIDC and Responses fixtures.
import { expect, test, type APIRequestContext, type APIResponse, type Page } from '@playwright/test'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdtemp, rm } from 'node:fs/promises'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { setTimeout as delay } from 'node:timers/promises'
import { oidcFixture } from './oidc-fixture'
import { binary } from './workspace'

export const secret = 'fake-credential-only-the-host-should-see'

export function call(name: string, args: object) {
  return { type: 'function_call', name, arguments: JSON.stringify(args) }
}

export function say(text: string) {
  return { type: 'message', role: 'assistant', content: [{ type: 'output_text', text }] }
}

type Step = (input: string) => object | Promise<object>

export async function responses() {
  let failure: unknown
  let count = 0
  const steps: Step[] = []
  const server = createServer(async (req, res) => {
    try {
      expect(req.url).toBe('/v1/responses')
      expect(req.headers.authorization).toBe('Bearer lumi-test-only')
      let body = ''
      for await (const chunk of req) body += chunk
      expect(body).not.toContain(secret)
      const next = steps.shift()
      if (!next) throw Error('Unexpected model request')
      const result = await next(JSON.stringify(JSON.parse(body).input))
      const id = ++count
      const item =
        'name' in result
          ? { ...result, id: 'fc_' + id, call_id: 'call_' + id }
          : { ...result, id: 'msg_' + id }
      const events = [
        { type: 'response.output_item.done', output_index: 0, item },
        {
          type: 'response.completed',
          response: { status: 'completed', usage: { total_tokens: 40 } },
        },
      ]
      res.writeHead(200, { 'Content-Type': 'text/event-stream' })
      res.end(events.map((event) => 'data: ' + JSON.stringify(event) + '\n\n').join(''))
    } catch (error) {
      failure ??= error
      res.writeHead(400).end()
    }
  })
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  const address = server.address()
  if (!address || typeof address === 'string') throw Error('Missing test server port')
  return {
    url: 'http://127.0.0.1:' + address.port + '/v1/responses',
    steps,
    check() {
      if (failure) throw failure
    },
    close() {
      server.close()
      server.closeAllConnections()
    },
  }
}

export async function json(response: APIResponse) {
  if (!response.ok()) throw Error(response.status() + ' ' + (await response.text()))
  return response.json()
}

export type Project = { id: string; revision: number }

type HostOptions = {
  auth?: Awaited<ReturnType<typeof oidcFixture>>
  model?: string
  executable?: string
  idleSeconds?: number
  limit?: number
}

export async function startHost(
  dir: string,
  { auth, model, executable = binary, idleSeconds = 0, limit }: HostOptions = {},
) {
  if (model && !executable.includes('/debug/')) {
    throw Error('Local Responses fixtures require a debug Lumi executable')
  }
  const server = spawn(
    executable,
    ['serve', '--port', String(auth?.port ?? 0), '--data-dir', dir],
    {
      cwd: dir,
      env: {
        ...auth?.env,
        PATH: process.env.PATH,
        HOME: dir,
        OPENAI_API_KEY: model ? 'lumi-test-only' : '',
        LUMI_TEST_RESPONSES_URL: model,
        LUMI_IDLE_SECONDS: String(idleSeconds),
        LUMI_MAX_RUNNING_MACHINES: limit === undefined ? undefined : String(limit),
      },
      stdio: ['ignore', 'pipe', 'inherit'],
    },
  )
  const done = once(server, 'exit')
  async function stop() {
    if (server.exitCode !== null || server.signalCode !== null) return
    server.kill('SIGINT')
    const timer = setTimeout(() => server.kill('SIGKILL'), 90000)
    try {
      const [code, signal] = await done
      expect(code, 'Lumi shutdown failed ' + (signal ?? '')).toBe(0)
    } finally {
      clearTimeout(timer)
    }
  }
  const lines = createInterface({ input: server.stdout })
  try {
    const line = await Promise.race([
      lines[Symbol.asyncIterator]().next(),
      delay(60000, undefined, { ref: false }),
    ])
    const base = String(line?.value).match(/http:\/\/127\.0\.0\.1:\d+/)?.[0]
    if (!base) throw Error('Lumi did not start in the temporary workspace')
    if (auth) expect(base).toBe(auth.base)
    return { base, shutdown: stop }
  } catch (error) {
    await stop()
    throw error
  } finally {
    lines.close()
    server.stdout.resume()
  }
}

export function scriptedTurns(
  owner: APIRequestContext,
  base: string,
  model: Awaited<ReturnType<typeof responses>>,
) {
  return async function turn(p: Project, prompt: string, ...steps: Step[]) {
    model.steps.push(...steps)
    const response = await owner.post(base + '/api/projects/' + p.id + '/agent', {
      data: { prompt, revision: p.revision },
      timeout: 180000,
    })
    model.check()
    const body = await response.text()
    expect(response.ok(), body).toBe(true)
    expect(body).not.toContain(secret)
    expect(model.steps.length, body).toBe(0)
    const events = body
      .trim()
      .split('\n')
      .map((line) => JSON.parse(line))
    const last = events.at(-1)
    expect(last, body).toMatchObject({ project: { id: p.id, revision: p.revision + 1 } })
    p.revision = last.project.revision
    return { last, events }
  }
}

export async function agentFixture(page: Page) {
  test.skip(
    process.env.LUMI_KVM_TEST !== '1' || !binary.includes('/debug/'),
    'Requires KVM and the debug loopback Responses transport',
  )
  test.setTimeout(600000)
  const dir = await mkdtemp(join(tmpdir(), 'ld-'))
  const model = await responses()
  const auth = await oidcFixture(dir)
  const base = auth.base
  const owner = page.request
  const path = (p: Project) => base + '/api/projects/' + p.id
  const data = (p: Project) => ({ revision: p.revision })
  async function command(p: Project, action: string) {
    return json(await owner.post(path(p) + '/' + action, { data: data(p), timeout: 180000 }))
  }
  async function runtime(p: Project, action: string) {
    return json(await owner.post(path(p) + '/runtime', { data: { action }, timeout: 120000 }))
  }
  const turn = scriptedTurns(owner, base, model)
  let shutdown: (() => Promise<void>) | undefined
  async function restart(idleSeconds = 0, limit?: number) {
    await shutdown?.()
    shutdown = (await startHost(dir, { auth, model: model.url, idleSeconds, limit })).shutdown
  }
  async function close() {
    model.close()
    try {
      await shutdown?.()
    } finally {
      auth.close()
      await rm(dir, { recursive: true, force: true })
    }
  }
  return { dir, auth, base, owner, path, data, command, runtime, turn, restart, close }
}
