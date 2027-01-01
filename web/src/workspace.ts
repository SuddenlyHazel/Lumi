export const templates = {
  energy: { title: 'Home energy', description: 'Explore electricity use by hour.' },
  spending: { title: 'Spending tracker', description: 'See where your money goes.' },
  focus: { title: 'Focus log', description: 'Track focused time across the week.' },
} as const

export type Example = keyof typeof templates
export type Brief = { title: string; description: string; starter: Example | 'blank' }
export type Project = Brief & { id: string; revision: number }
export type HostForward = { service: string; protocol: 'tcp' | 'udp'; listen: string }
export type PublishedApp = {
  id: string
  title: string
  version: number
  publishedAt: number
}

export function publishedLink(id: string) {
  return '/auth/app/' + encodeURIComponent(id)
}

export type Host = {
  operations?: boolean
  agent: { ready: boolean; model?: string; reason?: string }
  version: string
  sqlite: string
  vm: null | { version: string; status: string }
  frameSrc?: string | null
}

export class RequestError extends Error {
  readonly traceId?: string

  constructor(message: string, response: Response) {
    super(message)
    const id = response.headers.get('X-Trace-Id')
    if (id && /^[0-9a-f]{32}$/.test(id)) this.traceId = id
  }
}

function checkSession(response: Response) {
  if (response.status === 401) {
    location.replace('/')
    throw Error('Sign in to Lumi to continue.')
  }
}

export async function request<T>(
  path: string,
  input?: Project | Brief,
  signal?: AbortSignal,
): Promise<T> {
  const response = await fetch(
    '/api/' + path,
    input
      ? {
          method: 'id' in input ? 'PUT' : 'POST',
          signal,
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(input),
        }
      : { signal },
  )
  checkSession(response)
  if (!response.ok) {
    if (response.status === 409) throw new RequestError(await response.text(), response)
    throw new RequestError(
      'Could not access your workspace. Check that Lumi is running and try again.',
      response,
    )
  }
  return response.json()
}

export type PortRequest = {
  service: string
  protocol: 'tcp' | 'udp'
  port: number
  reason: string
}
export type PortPolicy = { revision: number; autoAccept: string | null }
export type PortRecord = PortRequest & {
  automatic: 'queued' | 'accepted' | 'blocked' | null
  id: number
  project: string
  title: string
  owner: string
  status: 'pending' | 'approved' | 'denied' | 'revoked'
  listen: string | null
  draft: boolean
  published: boolean
  listening: boolean
  reserved: boolean
}
export type PortDecision =
  | { action: 'approve'; listen: string; expected: Exclude<PortRecord['status'], 'approved'> }
  | { action: 'deny' | 'revoke' }

export function reviewPort(id: number, decision: PortDecision) {
  return updateNetwork('requests/' + id, 'POST', decision)
}

export function savePortPolicy(policy: PortPolicy) {
  return updateNetwork('policy', 'PUT', policy)
}

async function updateNetwork(
  path: string,
  method: 'PUT' | 'POST',
  decision: PortPolicy | PortDecision,
) {
  const response = await fetch('/api/network/' + path, {
    method,
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(decision),
    redirect: 'error',
  })
  checkSession(response)
  if (!response.ok) {
    const message =
      response.status === 422
        ? method === 'PUT'
          ? 'Enter a valid host IPv4 address.'
          : 'Enter a valid IPv4 address and port.'
        : [400, 403, 404, 409].includes(response.status)
          ? await response.text()
          : ''
    throw new RequestError(
      message || 'Couldn’t save network changes. Refresh Network and try again.',
      response,
    )
  }
}

export type ConnectionRequest = { name: string; host: string }
export type Connection = ConnectionRequest & { id: string; enabled: boolean }
export type ChatMessage = {
  role: 'user' | 'assistant'
  content: string
  connectionRequests?: ConnectionRequest[]
  portRequests?: PortRequest[]
}
export type AppState = {
  ready: boolean
  history: ChatMessage[]
  version?: number
  commit?: string | null
}
export type TurnResult = { project: Project; app: AppState; warning?: string }
export type Runtime = {
  state: 'active' | 'idle' | 'suspended' | 'stopped' | 'unavailable' | 'starting'
  alwaysOn: boolean
  network: boolean
  editing?: boolean
  url: string | null
  error?: string
}
export type RuntimeAction =
  'start' | 'stop' | 'suspend' | 'restart' | 'always-on' | 'auto' | 'network-on' | 'network-off'
export type Version = {
  version: number
  commit: string
  created: number
  summary: string
}
export type VersionChanges = {
  version: number
  files: string[]
  diff: string
}

// Only Lumi's project-specific host gets a real origin in the iframe. A
// same-origin document with both script and origin access could escape it.
export function previewURL(projectId: string, frameSrc: Host['frameSrc'], raw: string | null) {
  if (!raw) return undefined
  try {
    const url = new URL(raw)
    if (
      url.origin !== window.location.origin &&
      ((url.protocol === 'http:' &&
        url.hostname === projectId + '.localhost' &&
        url.port &&
        frameSrc === 'http://*.localhost:' + url.port) ||
        (url.protocol === 'https:' &&
          !url.port &&
          /^[a-z2-7]{52}$/.test(projectId) &&
          frameSrc?.startsWith('https://*.') &&
          url.origin === frameSrc.replace('*', projectId))) &&
      !url.username &&
      !url.password &&
      url.pathname === '/' &&
      !url.search &&
      !url.hash
    )
      return url.href
  } catch {
    return undefined
  }
}

// A preview can outlive the studio session. Let the builder offer sign-in
// without navigating away from the open app and any unsent chat text.
export async function pollPreview(id: string): Promise<Runtime | null> {
  const response = await fetch('/api/projects/' + id + '/runtime')
  if (response.status === 401) return null
  if (!response.ok) throw new RequestError('Could not check the app server.', response)
  return response.json()
}

export async function projectRequest<T>(
  id: string,
  path: string,
  body?: object,
  signal?: AbortSignal,
): Promise<T> {
  const response = await fetch(
    '/api/projects/' + id + '/' + path,
    body
      ? {
          method: 'POST',
          signal,
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(body),
        }
      : { signal },
  )
  checkSession(response)
  if (!response.ok) {
    const text = await response.text()
    throw new RequestError(text || 'Could not update this project. Please try again.', response)
  }
  return response.json()
}

export async function writeConnection(
  path: string,
  method: 'POST' | 'PUT' | 'DELETE',
  body?: object,
): Promise<void> {
  const response = await fetch('/api/' + path, {
    method,
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
    redirect: 'error',
  })
  checkSession(response)
  if (!response.ok) {
    // Only display a local message. A proxy might echo a submitted key in an error.
    const message =
      response.status === 400
        ? 'Check the service host, connection name and key, then try again.'
        : response.status === 409
          ? 'This connection changed or is in use. Reopen Connections and try again.'
          : 'Could not update this connection. Please try again.'
    throw new RequestError(message, response)
  }
}

export type AgentEvent =
  | { activity: string }
  | { message: string }
  | { refresh: true }
  | { connectionRequest: ConnectionRequest }
  | { error: string }
  | TurnResult

export async function* agentTurn(
  project: Project,
  prompt: string,
  signal: AbortSignal,
): AsyncGenerator<AgentEvent> {
  const response = await fetch('/api/projects/' + project.id + '/agent', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    signal,
    body: JSON.stringify({ revision: project.revision, prompt }),
  })
  checkSession(response)
  if (!response.ok || !response.body)
    throw new RequestError('Could not start Lumi. Reopen the project and try again.', response)
  const reader = response.body.pipeThrough(new TextDecoderStream()).getReader()
  let pending = ''
  try {
    while (true) {
      const { value, done } = await reader.read()
      if (done) break
      pending += value
      const lines = pending.split('\n')
      pending = lines.pop()!
      for (const line of lines) {
        const event: AgentEvent = JSON.parse(line)
        if ('error' in event) throw new RequestError(event.error, response)
        yield event
        if ('project' in event) return
      }
    }
  } catch (e) {
    if (signal.aborted || e instanceof RequestError) throw e
  } finally {
    await reader.cancel().catch(() => {})
  }
  throw new RequestError(
    'The connection closed early. Reopen this project to check the last save.',
    response,
  )
}
