// Transport between the Lumi host and Pi. A fresh bridge attaches to the
// project's saved Pi session for the duration of a single edit lease.
import { randomUUID } from 'node:crypto'
import { execFileSync } from 'node:child_process'
import { homedir } from 'node:os'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { VERSION } from '@earendil-works/pi-coding-agent'
import browser from './browser.cjs'
import { openProject, runPi } from './pi.mjs'

const directory = join(homedir(), '.lumi-agent')
const abort = new AbortController()
const lines = createInterface({ input: process.stdin, crlfDelay: Infinity })
const input = lines[Symbol.asyncIterator]()
lines.once('close', () => abort.abort())

function send(message) {
  process.stdout.write(JSON.stringify({ jsonrpc: '2.0', ...message }) + '\n')
}

async function read() {
  const { done, value } = await input.next()
  if (done) throw new Error('Host disconnected')
  return JSON.parse(value)
}

async function request(method, params) {
  const id = randomUUID()
  send({ id, method, params })
  const reply = await read()
  if (reply.id !== id || !('result' in reply)) throw new Error('Invalid host reply')
  return reply.result
}

function mcp(method, params, id) {
  return request('_lumi/mcp', { jsonrpc: '2.0', method, params, id })
}

// The host binds the whole MCP session to this project. Pi can request a
// fresh directory during the turn without passing a project ID or owner.
async function mcpTool(name, args = {}) {
  const id = randomUUID()
  const reply = await mcp('tools/call', { name, arguments: args }, id)
  const text = reply.result?.content?.[0]?.text
  if (reply.id !== id || typeof text !== 'string')
    throw new Error(
      name === 'project_context' ? 'Project unavailable' : 'Lumi could not process this tool call.',
    )
  if (reply.result.isError) throw new Error(text)
  return text
}

async function brief() {
  await mcp(
    'initialize',
    {
      protocolVersion: '2025-06-18',
      capabilities: {},
      clientInfo: { name: 'lumi-pi', version: '1' },
    },
    1,
  )
  await mcp('notifications/initialized', {})
  return mcpTool('project_context')
}

// Pi's Responses provider sees a normal fetch response. Only the request body
// crosses the pipe. No guest listener, provider key or direct network connection is required.
async function relay(_url, options) {
  abort.signal.throwIfAborted()
  const id = randomUUID()
  send({ id, method: '_lumi/respond', params: JSON.parse(options.body) })
  let line = await read()
  if (line.id === id && line.result?.error) {
    return Response.json({ error: { message: line.result.error } }, { status: line.result.status })
  }
  const stream = new ReadableStream({
    async start(controller) {
      while (line.method === '_lumi/event' && line.params.id === id) {
        controller.enqueue(Buffer.from('data: ' + JSON.stringify(line.params.event) + '\n\n'))
        line = await read()
      }
      if (line.id !== id || line.result?.status !== 200)
        throw new Error('Model response interrupted')
      controller.close()
    },
  })
  return new Response(stream, { headers: { 'content-type': 'text/event-stream' } })
}

function project(action, state) {
  try {
    return JSON.parse(
      execFileSync('python3', ['-I', join(import.meta.dirname, 'project.py'), action], {
        input: JSON.stringify(state),
        encoding: 'utf8',
        maxBuffer: 128 * 1024 * 1024,
        timeout: 90000,
      }),
    )
  } catch (error) {
    // Even after the host closes stdin, a failed reconciliation must make
    // the host stop this VM and reopen the accepted commit on the next boot.
    if (action === 'begin' || action === 'rollback') process.exitCode = 1
    throw error
  }
}

let browserUsed = false
const browserTool = {
  name: 'browser',
  label: 'Browser',
  description:
    'Test the running app in Chromium. Open or reload after edits. The page stays open for this request.',
  parameters: {
    type: 'object',
    additionalProperties: false,
    required: ['action', 'selector', 'value'],
    properties: {
      action: {
        type: 'string',
        enum: [
          'open',
          'reload',
          'inspect',
          'click',
          'fill',
          'press',
          'select',
          'resize',
          'screenshot',
          'logs',
        ],
      },
      selector: { type: 'string', description: 'CSS or Playwright selector, otherwise empty' },
      value: {
        type: 'string',
        description: 'App path, text, key, option, or size like 390x844. Empty when unused.',
      },
    },
  },
  async execute(_id, args) {
    if (!browserUsed || ['open', 'reload'].includes(args.action)) {
      execFileSync('python3', ['-I', join(import.meta.dirname, 'serve.py'), 'refresh'], {
        timeout: 45000,
      })
    }
    browserUsed = true
    const { text, image } = await browser.run(args)
    const content = [{ type: 'text', text }]
    if (image) content.push({ type: 'image', mimeType: 'image/png', data: image })
    return { content, details: {} }
  },
}

function updates(sessionId, checkpoint) {
  const update = (sessionUpdate, data) =>
    send({ method: 'session/update', params: { sessionId, update: { sessionUpdate, ...data } } })
  return (event) => {
    const { toolCallId, toolName, args } = event
    if (event.type === 'connection_request') {
      update('connection_request', { name: event.name, host: event.host })
    } else if (event.type === 'tool_execution_start') {
      const verb =
        {
          read: 'Reading',
          write: 'Writing',
          edit: 'Editing',
          bash: 'Running a command',
          install_packages: 'Installing system packages',
          list_deployments: 'Checking recent deployments',
          get_deployment: 'Checking deployment details',
          test_deployment: 'Testing the draft in a temporary machine',
          browser: 'Browser',
          discover_services: 'Finding services in other apps',
          request_connection: 'Requesting a connection',
          request_port: 'Requesting a host port',
          list_port_requests: 'Checking port requests',
          grep: 'Searching',
          ls: 'Listing',
          find: 'Finding',
        }[toolName] ?? toolName
      update('tool_call', {
        toolCallId,
        title: (verb + ' ' + (args.path ?? args.action ?? '')).trim(),
        status: 'in_progress',
      })
    } else if (event.type === 'tool_execution_end') {
      update('tool_call_update', { toolCallId, status: event.isError ? 'failed' : 'completed' })
    } else if (
      event.type === 'turn_end' &&
      event.toolResults.some((tool) => ['write', 'edit', 'bash'].includes(tool.toolName))
    ) {
      // Pi can run several tools in parallel. Refresh once after the batch,
      // and only when the files actually changed.
      try {
        const preview = project('preview', { stamp: checkpoint.stamp })
        if (preview.stamp !== checkpoint.stamp) {
          checkpoint.stamp = preview.stamp
          checkpoint.touched = true
          if (preview.ready) update('app_refresh', {})
        }
      } catch {
        // Incomplete edits need to remain repairable. Finish retries refresh
        // and reports any persistent startup problem alongside the saved code.
      }
    } else if (
      event.type === 'message_end' &&
      event.message.role === 'assistant' &&
      ['stop', 'toolUse'].includes(event.message.stopReason)
    ) {
      for (const c of event.message.content)
        if (c.type === 'text' && c.text.trim()) update('agent_message_chunk', { content: c })
    } else if (event.type === 'auto_retry_start' || event.type === 'auto_compaction_start') {
      update('tool_call', {
        toolCallId: randomUUID(),
        title:
          event.type === 'auto_retry_start'
            ? 'Retrying the model request'
            : 'Summarizing earlier messages',
      })
    }
  }
}

async function prompt(message, manager) {
  const state = message.params._meta
  const source = project('begin', { commit: state.commit })
  const checkpoint = { base: source.base, stamp: source.stamp }
  let accepted = false
  try {
    const context = [
      'Current project and brief:',
      await brief(),
      'Tracked files:',
      JSON.stringify(source.files),
      'Current Git history:',
      source.commits,
      'Recent activity (newest first):',
      JSON.stringify(state.turns),
    ].join('\n')
    const leaf = await runPi({
      directory,
      manager,
      state,
      context,
      prompt: message.params.prompt[0].text,
      browser: browserTool,
      mcpTool,
      installPackages: (id) => request('_lumi/install_packages', id),
      testDeployment: (id) => request('_lumi/test_deployment', id),
      fetch: relay,
      signal: abort.signal,
      notify: updates(manager.getSessionId(), checkpoint),
    })
    // Forward the commit and its service declarations in the same receipt.
    const result = project('finish', { ...checkpoint, browser: browserUsed })
    result.pi = { id: manager.getSessionId(), leaf }
    send({ id: message.id, result: { stopReason: 'end_turn', _meta: result } })
    accepted = (await read()).method === '_lumi/commit'
  } finally {
    try {
      await browser.close()
    } finally {
      if (!accepted) project('rollback', { ...checkpoint, browser: browserUsed })
    }
  }
}

async function main() {
  let manager
  for (;;) {
    const { done, value } = await input.next()
    if (done) return
    const message = JSON.parse(value)
    const { id, method, params } = message
    if (method === 'initialize') {
      send({
        id,
        result: {
          protocolVersion: 1,
          agentCapabilities: { loadSession: true },
          authMethods: [],
          agentInfo: { name: 'Pi', version: VERSION },
        },
      })
    } else if (method === 'session/new' || method === 'session/load') {
      manager = openProject(directory, params._meta?.leaf, params.sessionId)
      send({ id, result: { sessionId: manager.getSessionId() } })
    } else if (
      method === 'session/prompt' &&
      manager &&
      params.sessionId === manager.getSessionId()
    ) {
      try {
        await prompt(message, manager)
      } catch (error) {
        if (!abort.signal.aborted) {
          let message = error.message
          if (error.status === 66) {
            message =
              'The saved Git version is missing. Recover the project disk from a checkpoint or backup.'
          } else if (error.cmd) {
            message = 'Check the project files and /data/lumi-server.log.'
          }
          send({ id, error: { code: -32001, message: message.slice(0, 500) } })
        }
      }
      return
    } else send({ id, error: { code: -32601, message: 'Unknown request' } })
  }
}
try {
  await main()
} finally {
  lines.close()
}
