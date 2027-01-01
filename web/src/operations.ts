export type Job = {
  name: string
  state: string
  retries: number
  port?: number
  exitCode?: number
  reason?: string
}
export type Machine = {
  id: string
  project: string
  owner: string
  title: string
  published: boolean
  enabled: boolean
  state: string
  always?: boolean
  editing?: boolean
  lastActive?: number
  boot?: string
  uptime?: number
  wakeReason?: string
  leases?: number
  cpu?: number
  rss?: number
  disk: number
  logical: number
  suspended: number
  tcp?: number
  udp?: number
  drops?: number
  error?: string
  wakeMs?: number
  forwards: { service: string; protocol: string; listen: string; listening: boolean }[]
  services: {
    exports?: Record<string, { port: number; protocol: string }>
    imports?: Record<string, { port: number; protocol: string; service: string }>
  }
  guest?: {
    memory: number
    total: number
    disk: number
    size: number
    at: number
    processes: { pid: number; name: string; rss: number; seconds: number }[]
    report?: { web: boolean; jobs: Job[] }
  }
}
export type Board = {
  at: number
  running: number
  reserved: number
  limit: number
  maximum: number
  private: boolean
  connections: number
  drops: number
  config: {
    version: string
    agentPrivileges: string
    idleSeconds: number
    vcpus: number
    memory: number
  }
  host: {
    uptime?: number
    kernel?: string
    kvm: string
    cpu?: number
    cores: number
    memory: number
    total: number
    disk: number
    size: number
    free: number
    scanned: number
    storage: {
      disks: number
      suspended: number
      checkpoints: number
      database: number
      runtime: number
      logs: number
      other: number
      incomplete: boolean
    }
  }
  machines: Machine[]
  alerts: { key: string; vm?: string; message: string; since: number }[]
  thresholds: { cpu: number; memory: number; disk: number }
}
export type Point = [number, number | null, number, number]
export type History = {
  points: Point[]
  wakes?: {
    count: number
    completed: number
    averageMs: number | null
    reasons: { reason: string; count: number; latest: number }[]
  }
  deployments: { id: string; kind: string; status: string; startedAt: number; version: number }[]
}
export type Entry = {
  at: number
  component: string
  level: string
  message: string
  trace?: string
  actor?: string
  vm?: string
  title?: string
  owner?: string
  role?: string
  deployment?: string
}

export function bytes(value?: number) {
  if (value == null) return '—'
  const power = Math.min(4, Math.max(0, Math.floor(Math.log2(value || 1) / 10)))
  return (
    (value / 1024 ** power).toLocaleString(undefined, { maximumFractionDigits: 1 }) +
    ' ' +
    ['B', 'KiB', 'MiB', 'GiB', 'TiB'][power]
  )
}
export const percent = (v?: number) => (v == null ? '—' : v.toFixed(1) + '%')
export const time = (at?: number) => (at ? new Date(at * 1000).toLocaleString() : '—')
export const role = (vm: Machine) =>
  vm.published ? (vm.enabled ? 'Published' : 'Unpublished') : 'Draft'
export const running = (m: Machine) => ['idle', 'active'].includes(m.state)
export function health(m: Machine) {
  if (!running(m)) return m.state
  const report = m.guest?.report
  if (!m.guest) return 'unknown'
  if (!report?.web || report.jobs.some((j) => ['failed', 'retrying'].includes(j.state)))
    return 'failing'
  return 'healthy'
}

export async function submit<T>(path: string, data: object, signal?: AbortSignal): Promise<T> {
  const response = await fetch('/api/operations/' + path, {
    method: 'POST',
    signal,
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(data),
  })
  if (response.status === 401) location.replace('/')
  if (!response.ok)
    throw Error((await response.text()) || 'Unavailable. Check permissions and machine state.')
  return response.json()
}

export function duration(seconds?: number) {
  if (seconds == null) return '—'
  if (seconds < 1 && seconds > 0) return '<1s'
  const d = Math.floor(seconds / 86400),
    h = Math.floor(seconds / 3600) % 24,
    m = Math.floor(seconds / 60) % 60,
    s = Math.floor(seconds) % 60
  if (d) return d + 'd ' + h + 'h'
  if (h) return h + 'h ' + m + 'm'
  if (m) return m + 'm ' + s + 's'
  return s + 's'
}
