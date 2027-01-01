// Run the real SDK and native file tools against a scripted Responses transport.
import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'
import { openProject, runPi } from './pi.mjs'

function completion(item) {
  const events = [
    { type: 'response.output_item.done', output_index: 0, item },
    { type: 'response.completed', response: { status: 'completed', usage: { total_tokens: 40 } } },
  ]
  return new Response(events.map((event) => 'data: ' + JSON.stringify(event) + '\n\n').join(''), {
    headers: { 'Content-Type': 'text/event-stream' },
  })
}

function say(text) {
  return {
    type: 'message',
    role: 'assistant',
    id: 'msg_1',
    content: [{ type: 'output_text', text }],
  }
}

function project(t) {
  const previous = process.cwd()
  const root = mkdtempSync(join(tmpdir(), 'lumi-pi-'))
  t.after(() => {
    process.chdir(previous)
    rmSync(root, { recursive: true })
  })
  process.chdir(root)
  writeFileSync('index.html', '<title>Saved tool observation</title>')
  const directory = join(root, 'state')
  const state = {
    model: 'test-model',
    history: [
      { role: 'user', content: 'Earlier prompt' },
      { role: 'assistant', content: 'Earlier answer' },
    ],
  }
  const activity = []
  const services = []
  const forms = []
  const mcpCalls = []
  const installs = []
  const tests = []
  async function run(accepted, prompt, ...outputs) {
    const manager = openProject(directory, accepted?.leaf, accepted?.id)
    const requests = []
    const leaf = await runPi({
      directory,
      manager,
      state,
      context: 'Current project and brief: Test project',
      prompt,
      installPackages: async (id) => {
        installs.push(id)
        return { installed: true }
      },
      testDeployment: async (id) => {
        tests.push(id)
        return { deployment: { status: 'failed', error: 'A service did not start.' } }
      },
      mcpTool: async (name, args) => {
        mcpCalls.push({ name, args })
        return JSON.stringify(name === 'request_port' ? { status: 'staged' } : services)
      },
      signal: new AbortController().signal,
      browser: {
        name: 'browser',
        label: 'Browser',
        description: 'Test browser',
        parameters: { type: 'object', properties: {} },
        execute: async () => ({ content: [{ type: 'text', text: 'Browser passed' }], details: {} }),
      },
      notify(event) {
        if (event.type === 'tool_execution_start') activity.push(event.toolName)
        if (event.type === 'connection_request') forms.push(event)
      },
      async fetch(url, options) {
        assert.equal(url, 'https://lumi.invalid/v1/responses')
        const body = JSON.parse(options.body)
        requests.push(body)
        return completion(outputs.shift())
      },
    })
    assert.equal(outputs.length, 0)
    return { leaf, id: manager.getSessionId(), requests }
  }
  return { run, state, activity, forms, services, mcpCalls, installs, tests }
}

test('Pi can review deployments and test its draft offline without release controls', async (t) => {
  const { run, state, activity, mcpCalls, tests } = project(t)
  state.network = false
  const names = ['list_deployments', 'get_deployment', 'test_deployment']
  const calls = names.map((name, i) => ({
    type: 'function_call',
    name,
    arguments: JSON.stringify(i === 1 ? { id: 'attempt' } : {}),
    call_id: 'call_' + i,
    id: 'fc_' + i,
  }))
  const { requests } = await run(null, 'Fix the latest release', ...calls, say('Testing failed.'))
  assert.deepEqual(activity, names)
  assert.deepEqual(mcpCalls, [
    { name: 'list_deployments', args: {} },
    { name: 'get_deployment', args: { id: 'attempt' } },
  ])
  assert.deepEqual(tests, ['call_2'])
  const tools = requests[0].tools
  assert.ok(!tools.some((tool) => /publish|rollback/.test(tool.name)))
  for (const name of names) {
    const { parameters } = tools.find((tool) => tool.name === name)
    assert.equal(parameters.additionalProperties, false)
    assert.deepEqual(Object.keys(parameters.properties), name === 'get_deployment' ? ['id'] : [])
  }
  assert.match(JSON.stringify(requests[0].input), /untrusted data/)
  const result = requests
    .at(-1)
    .input.find((item) => item.type === 'function_call_output' && item.call_id === 'call_2')
  assert.deepEqual(JSON.parse(result.output), {
    status: 'failed',
    error: 'A service did not start.',
  })
})

test('only an online extended turn offers the system package tool', async (t) => {
  const { run, state, installs, mcpCalls } = project(t)
  const offered = (r) => r.requests[0].tools.find((tool) => tool.name === 'install_packages')
  const standard = await run(null, 'Inspect', say('Ready'))
  assert.equal(offered(standard), undefined)
  assert.match(
    JSON.stringify(standard.requests[0].input),
    /System package installation is disabled/,
  )
  state.installPackages = true
  state.network = false
  const offline = await run(standard, 'Inspect', say('Offline'))
  assert.equal(offered(offline), undefined)
  state.network = true
  const extended = await run(
    offline,
    'Use Lua',
    {
      type: 'function_call',
      name: 'install_packages',
      arguments: JSON.stringify({ packages: ['lua5.4', 'liblua5.4-dev'] }),
      call_id: 'call_lua',
      id: 'fc_lua',
    },
    say('Installed'),
  )
  assert.deepEqual(offered(extended).parameters.required, ['packages'])
  assert.deepEqual(installs, ['call_lua'])
  assert.deepEqual(mcpCalls, [])
  assert.match(JSON.stringify(extended.requests[1].input), /Packages installed in the draft/)
  state.installPackages = false
  assert.equal(offered(await run(extended, 'Inspect', say('Ready'))), undefined)
})

test('Pi imports existing chat, persists tool results, and resumes the accepted turn', async (t) => {
  const { run, activity } = project(t)
  const read = {
    type: 'function_call',
    name: 'read',
    arguments: '{"path":"index.html"}',
    call_id: 'call_1',
    id: 'fc_1',
  }
  const accepted = await run(null, 'Read index.html', read, say('First reply'))
  assert.equal(accepted.requests.length, 2)
  const initial = accepted.requests[0]
  assert.ok(initial.tools.some((t) => t.name === 'browser'))
  assert.match(JSON.stringify(initial.input), /Earlier prompt.*Earlier answer/)
  assert.match(JSON.stringify(accepted.requests[1].input), /Saved tool observation/)
  assert.deepEqual(activity, ['read'])
  // The process finished, but the host rejected this turn during save.
  const rejected = await run(accepted, 'Discard this request', say('Uncommitted reply'))
  const resumed = await run(accepted, 'Continue', say('Final reply'))
  assert.equal(resumed.id, accepted.id)
  assert.notEqual(resumed.leaf, rejected.leaf)
  const transcript = JSON.stringify(resumed.requests[0].input)
  assert.equal(transcript.split('Earlier prompt').length, 2)
  assert.match(transcript, /Saved tool observation.*First reply/)
  assert.doesNotMatch(transcript, /Uncommitted reply|Discard this request/)
  const replacement = await run(
    { id: 'another-session', leaf: 'missing' },
    'After recovery',
    say('Recovered'),
  )
  assert.match(JSON.stringify(replacement.requests[0].input), /Earlier answer/)
  assert.doesNotMatch(JSON.stringify(replacement.requests[0].input), /Final reply/)
})

test('Pi requests access without seeing secret values and resumes the same live session', async (t) => {
  const { run, state, forms } = project(t)
  const initial = await run(null, 'Start a project', say('Project created'))
  const target = { name: 'GITHUB_TOKEN', host: 'api.github.com' }
  state.connections = [{ ...target, enabled: false, secret: 'must-stay-private' }]
  const request = {
    type: 'function_call',
    name: 'request_connection',
    arguments: JSON.stringify(target),
    call_id: 'call_1',
    id: 'fc_1',
  }
  const edit = await run(initial, 'Show my repositories', request, say('Please connect GitHub'))
  assert.deepEqual(forms, [{ type: 'connection_request', ...target }])
  const first = edit.requests[0]
  assert.ok(first.tools.some((tool) => tool.name === 'request_connection'))
  const transcript = JSON.stringify(first.input)
  assert.match(transcript, /editing the live app directly/)
  assert.match(transcript, /discover_services.*exports.*imports.*weather\.lumi:19000/)
  assert.doesNotMatch(transcript, /import lumi|lumi\.mjs|subscribe\(topic/)
  assert.doesNotMatch(transcript, /temporary branch|deploys Git changes/)
  assert.match(transcript, /GITHUB_TOKEN.*api\.github\.com.*enabled.*false/)
  assert.doesNotMatch(JSON.stringify(edit.requests), /must-stay-private/)

  state.connections[0].enabled = true
  const resumed = await run(edit, 'Continue', say('Connected'))
  assert.equal(resumed.id, initial.id)
  const resumedTranscript = JSON.stringify(resumed.requests[0].input)
  assert.match(resumedTranscript, /GITHUB_TOKEN.*api\.github\.com.*enabled.*true/)
  assert.match(resumedTranscript, /Project created.*Connection requested.*Please connect GitHub/)
})

test('Reserved connection names and invalid destinations never open a form', async (t) => {
  const { run, state, forms } = project(t)
  state.network = false
  const calls = [
    { name: 'LUMI_PRIVATE_KEY', host: 'api.github.com' },
    { name: 'GITHUB_TOKEN', host: 'api.github.com/redirect' },
    { name: 'GITHUB_TOKEN', host: '127.0.0.1' },
  ].map((args, index) => ({
    type: 'function_call',
    name: 'request_connection',
    arguments: JSON.stringify(args),
    call_id: 'call_' + index,
    id: 'fc_' + index,
  }))
  const result = await run(null, 'Connect me', ...calls, say('No access yet'))
  assert.equal(forms.length, 0)
  assert.match(JSON.stringify(result.requests[0].input), /Internet access is off/)
  assert.match(JSON.stringify(result.requests.at(-1).input), /exact service hostname/)
})

test('Pi can discover private TCP and UDP services with internet access off', async (t) => {
  const { run, state, activity, forms, services } = project(t)
  state.network = false
  const provider = { project: 'a'.repeat(52), title: 'Weather station' }
  services.push(
    { ...provider, service: 'forecast', protocol: 'tcp', port: 9000 },
    { ...provider, service: 'readings', protocol: 'udp', port: 9001 },
  )
  const result = await run(
    null,
    'Find my other apps',
    {
      type: 'function_call',
      name: 'discover_services',
      arguments: '{}',
      call_id: 'call_1',
      id: 'fc_1',
    },
    say('Found two weather services'),
  )
  assert.deepEqual(activity, ['discover_services'])
  assert.deepEqual(forms, [])
  const [first, next] = result.requests
  const discovery = first.tools.find((tool) => tool.name === 'discover_services')
  assert.deepEqual(discovery.parameters.properties, {})
  assert.doesNotMatch(JSON.stringify(first.input), /Weather station/)
  const reply = next.input.find((item) => item.type === 'function_call_output')
  assert.deepEqual(JSON.parse(reply.output), services)
})

test('Pi sends the host an export and reason, with no operator controls', async (t) => {
  const { run, activity, mcpCalls } = project(t)
  const args = { service: 'mqtt', protocol: 'tcp', port: 1883, reason: 'Connect my sensors.' }
  const calls = ['request_port', 'list_port_requests'].map((name, i) => ({
    type: 'function_call',
    name,
    arguments: JSON.stringify(i ? {} : args),
    call_id: 'call_' + i,
    id: 'fc_' + i,
  }))
  const { requests } = await run(null, 'Connect my sensors', ...calls, say('Waiting for review.'))
  assert.deepEqual(activity, ['request_port', 'list_port_requests'])
  assert.deepEqual(mcpCalls, [
    { name: 'request_port', args },
    { name: 'list_port_requests', args: {} },
  ])
  const tool = requests[0].tools.find((tool) => tool.name === 'request_port')
  assert.deepEqual(tool.parameters.required, Object.keys(args))
  assert.equal(tool.parameters.additionalProperties, false)
  assert.match(JSON.stringify(requests[1].input), /staged/)
})
