<script lang="ts">
  import { onDestroy, onMount } from 'svelte'
  import { ArrowLeft, ArrowUpRight, Bell, ChevronRight, RefreshCw, X } from '@lucide/svelte'
  import { request } from './workspace'
  import {
    type Board,
    type History,
    type Machine,
    type Entry,
    bytes,
    percent,
    duration,
    time,
    role,
    health,
    running,
    submit,
  } from './operations'
  import Metric from './Metric.svelte'
  import HostInfo from './HostInfo.svelte'

  let { close }: { close: () => void } = $props()
  const tabs = ['Overview', 'Machines', 'Services', 'Logs', 'Storage', 'Alerts', 'Audit']
  const states = ['active', 'idle', 'suspended', 'stopped', 'busy']
  const storageNames = {
    disks: 'Machine disks and runtime files',
    suspended: 'Suspended state',
    checkpoints: 'Checkpoints and shared files',
    runtime: 'Runtime images and cache',
    database: 'Lumi database and journal',
    logs: 'Host log files',
    other: 'Other workspace files',
  }
  let tab = $state('Overview')
  let board = $state<Board>()
  let lastError = $state('')
  let actionError = $state('')
  let selected = $state('')
  let search = $state('')
  let stateFilter = $state('')
  let roleFilter = $state('')
  let sort = $state<'title' | 'rss' | 'cpu' | 'disk' | 'lastActive'>('title')
  let step = $state(5)
  let history = $state<History>()
  let entries = $state<Entry[]>([])
  let filters = $state<Record<string, string>>({})
  let reload = $state(0)
  let notice = $state('')
  let notifications = $state(false)
  let output = $state<Record<string, string | null>>()
  let outputSearch = $state('')
  let dialog: HTMLDialogElement
  let logDialog: HTMLDialogElement
  let action = $state('')
  let target = $state<Machine>()
  let reason = $state('')
  let limit = $state(1)
  let pending = $state(false)
  let machines = $derived(board?.machines ?? [])
  let current = $derived(machines.find((m) => m.id === selected))
  let filtered = $derived(
    machines
      .filter(
        (m) =>
          (!stateFilter || m.state === stateFilter || health(m) === stateFilter) &&
          (!roleFilter || role(m) === roleFilter) &&
          [m.title, m.id, m.owner].some((s) =>
            s.toLowerCase().includes(search.trim().toLowerCase()),
          ),
      )
      .sort((a, b) =>
        sort === 'title' ? a.title.localeCompare(b.title) : (b[sort] ?? -1) - (a[sort] ?? -1),
      ),
  )

  function navigate(name: string, id = '') {
    tab = name
    selected = name === 'Machines' ? id : ''
    filters = id ? { vm: id } : {}
    actionError = ''
    notice = ''
    window.scrollTo(0, 0)
  }
  function inventory(filter = '', order: typeof sort = 'title') {
    search = ''
    roleFilter = ''
    stateFilter = filter
    sort = order
    navigate('Machines')
  }
  function detail(id: string) {
    navigate('Machines', id)
  }
  function logs(vm = '', component = '') {
    navigate('Logs', vm)
    filters.component = component
  }
  function ask(name: string, m?: Machine) {
    action = name
    target = m
    reason = ''
    actionError = ''
    dialog.showModal()
  }
  async function control() {
    pending = true
    actionError = ''
    try {
      await submit('control', {
        action,
        vm: target?.id,
        boot: target?.boot,
        limit: action === 'capacity' ? limit : undefined,
        reason,
        confirm: true,
      })
      notice = 'Change applied. The next reading will show the updated state.'
      dialog.close()
      reload++
    } catch (e) {
      actionError = (e as Error).message
    } finally {
      pending = false
    }
  }
  let outputRequest: AbortController | undefined
  let outputSource = $state('')
  let outputError = $state('')
  function clearOutput() {
    outputRequest?.abort()
    outputRequest = undefined
    output = undefined
    outputSearch = ''
    outputSource = ''
    outputError = ''
  }
  onDestroy(clearOutput)

  async function readOutput(id: string, deployment?: string) {
    clearOutput()
    const request = new AbortController()
    outputRequest = request
    const m = machines.find((m) => m.id === id)
    outputSource =
      (m ? m.title + ' · ' + role(m) : id) +
      (deployment ? ' · Deployment ' + deployment : ' · Guest logs')
    logDialog.showModal()
    try {
      const result = await submit<Record<string, string | null>>(
        'output/' + id,
        { deployment },
        request.signal,
      )
      if (!request.signal.aborted && logDialog.open) output = result
    } catch (e) {
      if (!request.signal.aborted && logDialog.open) outputError = (e as Error).message
    }
  }

  onMount(() => {
    const controller = new AbortController()
    let timer: ReturnType<typeof setTimeout>
    async function refresh() {
      try {
        const next = await request<Board>('operations', undefined, controller.signal)
        if (next.at) {
          if (notifications && board) {
            for (const alert of next.alerts)
              if (!board.alerts.some((a) => a.key === alert.key && a.since === alert.since)) {
                new Notification('Lumi needs attention', { body: alert.message, tag: alert.key })
              }
          }
          if (!board) limit = next.limit
          board = next
        }
        lastError =
          next.at && Date.now() / 1000 - next.at > 30
            ? 'Readings are delayed. Showing the last available sample.'
            : ''
      } catch (e) {
        lastError = (e as Error).message
      }
      if (!controller.signal.aborted) timer = setTimeout(refresh, 5000)
    }
    void refresh()
    return () => {
      controller.abort()
      clearTimeout(timer)
    }
  })

  let queryError = $state('')
  $effect(() => {
    const controller = new AbortController()
    const signal = controller.signal
    const key = selected
    const range = step
    const view = tab
    const params = new URLSearchParams()
    for (const [name, value] of Object.entries(filters))
      if (value)
        params.set(
          name,
          ['from', 'until'].includes(name) ? String(new Date(value).getTime() / 1000) : value,
        )
    if (view === 'Audit') params.set('component', 'audit')
    void reload
    entries = []
    history = undefined
    queryError = ''
    async function load() {
      try {
        if (view === 'Overview' || key) {
          const result = await request<History>(
            'operations/history?step=' + range + (key ? '&vm=' + key : ''),
            undefined,
            signal,
          )
          if (!signal.aborted) history = result
        } else if (view === 'Logs' || view === 'Audit') {
          const rows = await request<Entry[]>('operations/logs?' + params, undefined, signal)
          if (!signal.aborted) entries = rows
        }
        if (!signal.aborted) queryError = ''
      } catch (e) {
        if (!signal.aborted) queryError = (e as Error).message
      }
    }
    let interval: ReturnType<typeof setInterval>
    const timer = setTimeout(() => {
      void load()
      interval = setInterval(load, 15000)
    }, 180)
    return () => {
      clearTimeout(timer)
      clearInterval(interval)
      controller.abort()
    }
  })
</script>

{#snippet metrics(b: Board, m?: Machine)}
  {const host = $derived(b.host)}
  {const points = $derived(history?.points ?? [])}
  <div class="row">
    <h2>{m ? 'Host resources used by this VM' : 'Host resources'}</h2>
    <select aria-label="Time range" bind:value={step}>
      <option value={5}>Past hour</option><option value={60}>Past day</option><option value={3600}>
        Past 30 days
      </option>
    </select>
  </div>
  <div class="grid">
    <Metric
      title="CPU"
      value={percent(m ? m.cpu : host.cpu)}
      note={m
        ? '100% per host core · ' + b.config.vcpus + ' vCPUs assigned'
        : host.cores + ' logical cores'}
      {points}
      index={1}
      {step}
      format={percent}
    />
    <Metric
      title={m ? 'Resident memory' : 'Memory'}
      value={bytes(m ? m.rss : host.memory)}
      note={m ? bytes(b.config.memory) + ' assigned to guest' : bytes(host.total) + ' total'}
      {points}
      index={2}
      {step}
      format={bytes}
    />
    <Metric
      title={m ? 'Allocated disk' : 'Workspace filesystem'}
      value={bytes(m ? m.disk : host.disk)}
      note={m
        ? bytes(m.logical) + ' virtual capacity'
        : bytes(host.free) + ' available of ' + bytes(host.size)}
      {points}
      index={3}
      {step}
      format={bytes}
    />
  </div>
{/snippet}

{#snippet machineLink(m: Machine)}
  <button class="link" onclick={() => detail(m.id)}>
    {m.title || 'Untitled'}<ChevronRight size={15} />
  </button>
  <small>{role(m)} · {m.owner.slice(0, 13)}</small>
{/snippet}

{#snippet alerts(b: Board)}
  <div class="panel">
    <div class="row">
      <h2>Needs attention</h2>
      <button onclick={() => logs('', 'alert')}>Alert history <ArrowUpRight size={14} /></button>
    </div>
    {#each b.alerts as a}
      {const vm = $derived(machines.find((m) => m.id === a.vm))}
      <div class="item">
        <div>
          <strong class="bad">{a.message}</strong><small>
            {vm ? vm.title + ' · ' + role(vm) : 'Host'} · Since {time(a.since)}
          </small>
        </div>
        {#if vm}<button onclick={() => detail(vm.id)}>Inspect machine</button>{/if}<button
          onclick={() => logs(a.vm)}
        >
          Logs
        </button>
      </div>
    {:else}<p>No open alerts.</p>{/each}
  </div>
{/snippet}

{#snippet services(m: Machine)}
  {const report = $derived(m.guest?.report)}
  <div class="item">
    <b>Web · 8080</b><span class={{ bad: health(m) === 'failing' && !report?.web }}>
      {!running(m)
        ? m.state
        : !m.guest
          ? 'Waiting for report'
          : report?.web
            ? 'Serving'
            : 'Unavailable'}
    </span>
  </div>
  {#each report?.jobs ?? [] as job}
    <div class="item">
      <b>{job.name}{job.port ? ' · ' + job.port : ''}</b><span
        class={{ bad: ['failed', 'retrying'].includes(job.state) }}
      >
        {job.state}{job.reason ? ' · ' + job.reason : ''}{job.exitCode != null
          ? ' · exit ' + job.exitCode
          : ''} · {job.retries} retries
      </span>
    </div>
  {/each}
  {#each Object.entries(m.services.exports ?? {}) as [name, service]}
    <div class="item">
      <b>{name}</b><span>Export · {service.protocol.toUpperCase()} {service.port}</span>
    </div>
  {/each}
{/snippet}

<main class="ops">
  <div class="row top">
    <button onclick={close}><ArrowLeft size={16} /> My workspace</button>
    {#if board}<small>Updated {new Date(board.at * 1000).toLocaleTimeString()}</small>{/if}
  </div>
  <h1>Operations</h1>
  <nav>
    {#each tabs as name}<button
        class={{ chosen: name === tab }}
        aria-current={name === tab ? 'page' : undefined}
        onclick={() => navigate(name)}
      >
        {name}{#if name === 'Alerts' && board?.alerts.length}<b>{board.alerts.length}</b>{/if}
      </button>{/each}
  </nav>
  {#if lastError || queryError}<p role="alert">{lastError || queryError}</p>{/if}
  {#if notice}<p role="status">{notice}</p>{/if}
  {#if !board}<p>Collecting host readings…</p>
  {:else if tab === 'Overview'}
    {@render metrics(board)}
    <div class="stats">
      {#each states as state}
        <button onclick={() => inventory(state)}>
          <strong>{machines.filter((m) => m.state === state).length}</strong>{state}
        </button>
      {/each}
      <button onclick={() => navigate('Storage')}>
        <strong>{board.reserved}{board.limit ? ' / ' + board.limit : ''}</strong>Slots used
      </button>
      <button onclick={() => inventory('healthy')}>
        <strong>{machines.filter((m) => health(m) === 'healthy').length}</strong>Healthy
      </button>
      <button
        class={{ bad: machines.some((m) => health(m) === 'failing') }}
        onclick={() => inventory('failing')}
      >
        <strong>{machines.filter((m) => health(m) === 'failing').length}</strong>With failures
      </button>
    </div>
    {@render alerts(board)}
    <div class="grid">
      {#each ['cpu', 'rss', 'disk'] as field}
        {const key = $derived(field as 'rss' | 'cpu' | 'disk')}
        <div class="panel">
          <div class="row">
            <h2>Top {key === 'rss' ? 'memory' : key === 'cpu' ? 'CPU' : 'disk'}</h2>
            <button onclick={() => inventory('', key)}>View all</button>
          </div>
          {#each machines
            .filter((m) => m[key] != null)
            .sort((a, b) => b[key]! - a[key]!)
            .slice(0, 5) as m}
            <div class="item">
              <div>{@render machineLink(m)}</div>
              <b>{key === 'cpu' ? percent(m.cpu) : bytes(m[key])}</b>
            </div>
          {:else}<p>No readings yet.</p>{/each}
        </div>
      {/each}
    </div>
    <div class="pair"><HostInfo {board} /></div>
  {:else if selected}
    <button onclick={() => navigate('Machines')}><ArrowLeft size={14} /> All machines</button>
    {#if current}
      {const m = $derived(current)}
      <div class="row">
        <div>
          <h2 class="title">{m.title || 'Untitled'}</h2>
          <p>
            {role(m)} · {m.state} · {m.always ? 'Always on' : 'Automatic'}{m.editing
              ? ' · Editing'
              : ''}
          </p>
        </div>
        <div class="tools">
          <button onclick={() => logs(m.id)}>View logs</button>
          {#if board.private}<button disabled={!running(m)} onclick={() => readOutput(m.id)}>
              Guest output
            </button>{/if}
          {#each ['suspend', 'restart', 'stop'] as name}<button
              disabled={!running(m) || m.editing}
              onclick={() => ask(name, m)}
            >
              {name}
            </button>{/each}
        </div>
      </div>
      <small>Owner {m.owner} · Machine {m.id}</small>
      {@render metrics(board, m)}
      <div class="panel">
        <div class="row">
          <h2>Wake history</h2>
          <button onclick={() => logs(m.id, 'lifecycle')}>Wake and stop history</button>
        </div>
        {#if m.wakeReason}<p>Running for {duration(m.uptime)} · Started by {m.wakeReason}</p>{/if}
        {#if history?.wakes}
          {const wakes = $derived(history.wakes)}
          <p>
            <strong>{wakes.count} {wakes.count === 1 ? 'wake' : 'wakes'}</strong> in the past {step ===
            5
              ? 'hour'
              : step === 60
                ? 'day'
                : '30 days'} ·
            {#if wakes.averageMs != null}
              Average uptime {duration(wakes.averageMs / 1000)} across {wakes.completed} completed {wakes.completed ===
              1
                ? 'run'
                : 'runs'}
            {:else}No completed runs in this range{/if}
          </p>
          {#each wakes.reasons as item}
            <div class="item">
              <b>{item.reason}</b><span>{item.count}×</span><small>
                Latest {time(item.latest)}
              </small>
            </div>
          {/each}
        {:else if !queryError}<p>Loading wake history…</p>{/if}
      </div>
      <div class="pair">
        <div class="panel">
          <h2>Services and jobs</h2>
          {@render services(m)}
        </div>
        <div class="panel">
          <h2>Network</h2>
          <p>
            {m.tcp ?? 0} TCP · {m.udp ?? 0} UDP · {m.drops ?? 0} host drops · {m.leases ?? 0} active leases
          </p>
          {#if m.error}<p class="bad">{m.error}</p>{/if}
          {#each Object.entries(m.services.imports ?? {}) as [name, service]}<div class="item">
              <b>Import · {name}</b><span>
                {service.service} · {service.protocol.toUpperCase()}
                {service.port}
              </span>
            </div>{/each}
          {#each m.forwards as port}<div class="item">
              <b>{port.service} · {port.listen}</b>{port.protocol} · {port.listening
                ? 'Listening'
                : 'Unavailable'}
            </div>{:else}<small>No forwarded ports</small>{/each}
        </div>
      </div>
      <div class="panel">
        <h2>Inside the guest</h2>
        {#if m.guest}
          <p>
            {bytes(m.guest.memory)} of {bytes(m.guest.total)} memory · {bytes(m.guest.disk)} of {bytes(
              m.guest.size,
            )} data disk · {time(m.guest.at)}
          </p>
          <div class="scroll">
            <table>
              <thead>
                <tr><th>Process</th><th>PID</th><th>Resident memory</th><th>CPU seconds</th></tr>
              </thead>
              <tbody>
                {#each m.guest.processes as process}<tr>
                    <td>{process.name}</td><td>{process.pid}</td><td>{bytes(process.rss)}</td><td>
                      {process.seconds}
                    </td>
                  </tr>{/each}
              </tbody>
            </table>
          </div>
        {:else}<p>Readings are available only while the guest is running and responding.</p>{/if}
      </div>
      <div class="panel">
        <div class="row">
          <h2>App deployments</h2>
        </div>
        {#each history?.deployments ?? [] as d}
          <div class="item">
            <div><b>{d.kind} · v{d.version} · {d.status}</b><small>{time(d.startedAt)}</small></div>
            <button
              onclick={() => {
                logs('', 'deployment')
                filters.q = d.id
              }}
            >
              Stages
            </button>
            {#if board.private}<button onclick={() => readOutput(m.id, d.id)}>
                Private output
              </button>{/if}
          </div>
        {:else}<p>No deployment history.</p>{/each}
      </div>
    {:else}<p>Machine no longer available.</p>{/if}
  {:else if tab === 'Machines' || tab === 'Services'}
    <div class="tools">
      <input
        type="search"
        aria-label="Search machines"
        placeholder="App, owner or machine ID"
        bind:value={search}
      />
      <select aria-label="Machine state" bind:value={stateFilter}>
        <option value="">
          All states
        </option>{#each [...states, 'healthy', 'failing', 'unknown'] as s}<option value={s}>
            {s}
          </option>{/each}
      </select>
      <select aria-label="Machine role" bind:value={roleFilter}>
        <option value="">
          All roles
        </option>{#each ['Draft', 'Published', 'Unpublished'] as s}<option>{s}</option>{/each}
      </select>
      <select aria-label="Order machines" bind:value={sort}>
        <option value="title">App name</option><option value="cpu">Highest CPU</option><option
          value="rss"
        >
          Most memory
        </option><option value="disk">Largest disk</option><option value="lastActive">
          Last active
        </option>
      </select>
    </div>
    {#if tab === 'Machines'}
      <div class="panel scroll">
        <table>
          <thead>
            <tr>
              <th>App</th><th>Machine</th><th>Services</th><th>CPU</th><th>Host RAM</th><th>
                Disk
              </th><th>Last active</th>
            </tr>
          </thead>
          <tbody>
            {#each filtered as m}
              <tr>
                <td>{@render machineLink(m)}</td><td>{m.state}</td><td
                  class={{ bad: health(m) === 'failing' }}
                >
                  {running(m) ? health(m) : '—'}
                </td><td>{percent(m.cpu)}</td><td>{bytes(m.rss)}</td><td>{bytes(m.disk)}</td><td>
                  {time(m.lastActive)}
                </td>
              </tr>
            {:else}<tr><td colspan="7">No matching machines.</td></tr>{/each}
          </tbody>
        </table>
      </div>
      <p>
        VM CPU uses 100% per host core. Host RAM is resident memory. Busy means a lifecycle
        operation is in progress.
      </p>
    {:else}
      <div class="pair">
        {#each filtered as m}<div class="panel">
            <div class="row">
              <div>{@render machineLink(m)}</div>
              <button onclick={() => logs(m.id)}>Logs</button>
            </div>
            {@render services(m)}
          </div>{:else}<p>No matching services.</p>{/each}
      </div>
    {/if}
  {:else if tab === 'Storage'}
    <div class="pair">
      <div class="panel">
        <h2>Workspace storage</h2>
        <p>{bytes(board.host.free)} available · Scanned {time(board.host.scanned)}</p>
        {#each Object.entries(storageNames) as [key, name]}<div class="item">
            <span>{name}</span><strong>
              {bytes(board.host.storage[key as keyof typeof storageNames])}
            </strong>
          </div>{/each}
        <small>
          Allocated file blocks. Shared files count once. Guest logs live inside the disks.
        </small>
        {#if board.host.storage.incomplete}<p class="bad">
            Some files were unavailable during the scan.
          </p>{/if}
      </div>
      <div class="panel">
        <h2>Running machine limit</h2>
        <p>{board.running} running · {board.reserved} slots in use</p>
        {#if board.maximum}
          <p>Current limit {board.limit} · Configured maximum {board.maximum}</p>
          <div class="tools">
            <input
              aria-label="New machine limit"
              type="number"
              min="1"
              max={board.maximum}
              bind:value={limit}
            /><button
              disabled={!(limit >= 1 && limit <= board.maximum) || limit === board.limit}
              onclick={() => ask('capacity')}
            >
              Change limit
            </button>
          </div>
          <p>Only free slots can be reserved. Restarting Lumi restores the configured maximum.</p>
        {:else}<p>No configured limit. Set LUMI_MAX_RUNNING_MACHINES to enable adjustments.</p>{/if}
      </div>
    </div>
    <div class="panel scroll">
      <h2>Machine storage</h2>
      <table>
        <thead>
          <tr><th>App</th><th>Allocated</th><th>Virtual capacity</th><th>Suspended state</th></tr>
        </thead>
        <tbody>
          {#each machines
            .slice()
            .sort((a, b) => b.disk + b.suspended - (a.disk + a.suspended)) as m}
            <tr>
              <td>{@render machineLink(m)}</td><td>{bytes(m.disk)}</td><td>
                {bytes(m.logical)}
              </td><td>{bytes(m.suspended)}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {:else if tab === 'Alerts'}
    {@render alerts(board)}
    <div class="panel">
      <h2>Alert settings</h2>
      <p>
        Host thresholds are CPU {board.thresholds.cpu}%, memory {board.thresholds.memory}% and disk {board
          .thresholds.disk}%. Lumi also checks capacity, web and job failures, network errors and
        forwarded ports. Alerts open after three consecutive readings. Service failures need three
        separate guest reports.
      </p>
      {#if 'Notification' in window}
        <div class="tools">
          <button
            onclick={async () => {
              notifications =
                !notifications && (await Notification.requestPermission()) === 'granted'
              if (Notification.permission === 'denied')
                notice = 'Notifications are blocked in your browser.'
            }}
          >
            <Bell size={15} />{notifications ? 'Mute notifications' : 'Notify me in this tab'}
          </button>
        </div>
        <small>While Operations is open, your browser can notify you of new alerts.</small>
      {/if}
    </div>
  {:else}
    <div class="panel">
      <div class="row">
        <h2>{tab === 'Audit' ? 'Administrator activity' : 'Event log'}</h2>
        <button onclick={() => reload++}><RefreshCw size={15} /> Refresh</button>
      </div>
      <div class="tools">
        <input
          type="search"
          aria-label="Search events"
          placeholder="Search events or trace ID"
          bind:value={filters.q}
        />
        <select aria-label="Filter by machine" bind:value={filters.vm}>
          <option value="">All machines</option>{#each machines as m}<option value={m.id}>
              {m.title} · {role(m)} · {m.id.slice(0, 7)}
            </option>{/each}
        </select>
        <select aria-label="Filter by owner" bind:value={filters.owner}>
          <option value="">
            All owners
          </option>{#each [...new Set(machines.map((m) => m.owner))] as owner}<option value={owner}>
              {owner}
            </option>{/each}
        </select>
        <select aria-label="Filter by role" bind:value={filters.role}>
          <option value="">All roles</option><option value="draft">Draft</option><option
            value="published"
          >
            Published
          </option>
        </select>
        <select aria-label="Filter by level" bind:value={filters.level}>
          <option value="">All levels</option><option value="error">Error</option><option
            value="info"
          >
            Info
          </option>
        </select>
        {#if tab !== 'Audit'}<select
            aria-label="Filter by component"
            bind:value={filters.component}
          >
            <option value="">
              All components
            </option>{#each ['lifecycle', 'health', 'network', 'capacity', 'http', 'deployment', 'alert', 'audit'] as s}<option>
                {s}
              </option>{/each}
          </select>{/if}
        <label>From <input type="datetime-local" bind:value={filters.from} /></label>
        <label>Until <input type="datetime-local" bind:value={filters.until} /></label>
        <button onclick={() => (filters = {})}>Clear filters</button>
        {#if board.private && filters.vm && tab === 'Logs'}<button
            onclick={() => readOutput(filters.vm)}
          >
            Guest output
          </button>{/if}
      </div>
      <small>Latest 250 matching events · Local time</small>
      {#each entries as row}
        <div class="item">
          <div>
            <small>{time(row.at)} · {row.component} · {row.level}</small>
            <strong class={{ bad: row.level === 'error' }}>{row.message}</strong>
            {#if row.actor}<small>By {row.actor}</small>{/if}
            {#if row.trace}<small>Trace {row.trace}</small>{/if}
          </div>
          {#if row.vm}
            <button class="link" onclick={() => detail(row.vm!)}>
              {row.title || row.vm.slice(0, 10)} · {row.role ?? 'Machine'}
            </button>
            {#if row.deployment && board.private}<button
                onclick={() => readOutput(row.vm!, row.deployment)}
              >
                Private output
              </button>{/if}
          {/if}
        </div>
      {:else}<p>No matching events.</p>{/each}
    </div>
  {/if}
</main>

<dialog
  class="ops"
  bind:this={dialog}
  oncancel={(e) => {
    if (pending) e.preventDefault()
  }}
>
  <h2>
    {action === 'capacity'
      ? 'Set the running limit to ' + limit + '?'
      : action.toUpperCase() + ' ' + target?.title + '?'}
  </h2>
  {#if target}<p>{role(target)} · {target.id}</p>
    <p>
      This interrupts active connections. {action === 'restart'
        ? 'The VM will start again immediately.'
        : 'Always on will be turned off.'}
      {action === 'suspend' ? 'Traffic can wake it again.' : ''}
    </p>{/if}
  <form
    onsubmit={(e) => {
      e.preventDefault()
      void control()
    }}
  >
    <label>
      Reason for the audit log<input
        required
        maxlength="240"
        bind:value={reason}
        placeholder="Do not include secrets"
      />
    </label>
    {#if actionError}<p role="alert">{actionError}</p>{/if}
    <div class="tools">
      <button type="button" disabled={pending} onclick={() => dialog.close()}>Cancel</button>
      <button class="bad" disabled={pending || !reason.trim()}>
        {pending ? 'Applying…' : 'Confirm ' + action}
      </button>
    </div>
  </form>
</dialog>
<dialog
  class="ops output"
  bind:this={logDialog}
  onclose={() => {
    if (!logDialog.open) clearOutput()
  }}
>
  <div class="row">
    <h2>Private output</h2>
    <button aria-label="Close output" onclick={() => logDialog.close()}><X size={18} /></button>
  </div>
  <strong>{outputSource}</strong>
  <p>Access is recorded. Output can contain sensitive information.</p>
  <input
    type="search"
    aria-label="Search output"
    bind:value={outputSearch}
    placeholder="Filter lines"
  />
  {#if outputError}<p role="alert">{outputError}</p>
  {:else if output}
    {#each Object.entries(output) as [key, text]}
      <h3>{key}</h3>
      <pre>{text
          ?.split('\n')
          .filter((line) => line.toLowerCase().includes(outputSearch.toLowerCase()))
          .join('\n') || 'No available lines.'}</pre>
    {:else}<p>No output retained.</p>{/each}
  {:else}<p>Reading output…</p>{/if}
</dialog>

<style>
  .ops {
    width: min(1170px, 93%);
    font-size: 14px;
    overflow-wrap: anywhere;
    font-variant-numeric: tabular-nums;
  }
  main {
    padding-top: 26px;
  }
  h1 {
    font:
      540 clamp(38px, 5vw, 58px)/1.1 Fraunces,
      serif;
    margin: 25px 0;
    letter-spacing: -0.055em;
  }
  h2 {
    font-size: 19px;
    letter-spacing: -0.03em;
  }
  .title {
    font-size: 26px;
  }
  .row,
  .item,
  .tools,
  nav,
  .stats {
    display: flex;
    align-items: center;
    gap: 12px;
    flex-wrap: wrap;
  }
  .row,
  .item {
    justify-content: space-between;
  }
  .row + *,
  .panel > h2 + p,
  .panel > p + p {
    margin-top: 10px;
  }
  main > .row:not(.top) {
    margin-top: 20px;
  }
  nav {
    border-bottom: 1px solid var(--border);
    margin-bottom: 24px;
    gap: clamp(10px, 2vw, 30px);
  }
  nav button {
    padding: 10px 0 12px;
    color: var(--muted);
    border-bottom: 3px solid transparent;
  }
  nav button.chosen {
    color: var(--accent);
    border-color: currentColor;
  }
  nav b {
    border-radius: 20px;
    background: var(--accent);
    color: var(--panel);
    padding: 1px 7px;
  }
  .grid,
  .pair {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 16px;
  }
  .pair {
    grid-template-columns: repeat(2, minmax(0, 1fr));
  }
  main > .panel,
  .grid,
  .pair,
  .stats {
    margin: 16px 0;
  }
  .panel,
  .stats {
    border: 1px solid var(--line);
    border-radius: 18px;
    padding: 20px;
    background: var(--panel);
    min-width: 0;
  }
  .stats {
    padding: 10px;
    gap: 4px;
  }
  .stats button {
    flex: 1;
    flex-direction: column;
    color: var(--muted);
    gap: 3px;
    padding: 12px 8px;
    border-radius: 12px;
    text-transform: capitalize;
    white-space: nowrap;
  }
  .stats strong {
    font-size: 24px;
    color: var(--ink);
    letter-spacing: -0.045em;
  }
  .stats button:hover {
    background: var(--subtle);
  }
  .bad,
  .bad strong,
  [role='alert'] {
    color: light-dark(#ab3434, #ffa8a8);
  }
  small {
    display: block;
    font-size: 12px;
    color: var(--muted);
    margin: 4px 0;
  }
  .item {
    padding: 13px 0;
    border-top: 1px solid var(--line);
  }
  .item > :first-child {
    flex: 1;
    min-width: 100px;
  }
  .item:last-child {
    padding-bottom: 0;
  }
  .panel > p,
  .tools {
    margin: 14px 0;
  }
  .scroll {
    overflow: auto;
  }
  table {
    width: 100%;
    border-collapse: collapse;
    text-align: left;
  }
  td,
  th {
    white-space: nowrap;
    padding: 12px 16px 12px 0;
    border-bottom: 1px solid var(--line);
  }
  td:first-child {
    min-width: 150px;
    max-width: 270px;
    white-space: normal;
  }
  th {
    font-size: 12px;
    font-weight: 600;
    color: var(--muted);
  }
  tbody tr:last-child td {
    border-bottom: 0;
  }
  .link {
    color: var(--accent);
    text-align: left;
    justify-content: flex-start;
  }
  button:hover {
    color: var(--accent);
  }
  button:disabled {
    opacity: 0.5;
  }
  .tools {
    gap: 8px;
  }
  input,
  select,
  .tools button {
    padding: 9px 12px;
    border-radius: 11px;
    border: 1px solid var(--border);
    background: var(--field);
    max-width: 100%;
    min-width: 0;
  }
  .tools button {
    background: var(--subtle);
  }
  .tools button::first-letter {
    text-transform: uppercase;
  }
  input[type='search'] {
    flex: 1;
    min-width: min(100%, 210px);
  }
  .tools select {
    max-width: min(100%, 230px);
  }
  dialog.ops {
    max-width: 460px;
    border: 1px solid var(--border);
    color: var(--ink);
    background: var(--panel);
    border-radius: 20px;
    padding: 26px;
  }
  dialog.output {
    max-width: 800px;
  }
  dialog p,
  dialog input {
    margin: 12px 0;
  }
  dialog input {
    width: 100%;
  }
  dialog::backdrop {
    background: #20172975;
  }
  pre {
    white-space: pre-wrap;
    padding: 14px;
    background: var(--subtle);
    border-radius: 12px;
  }
  @media (max-width: 820px) {
    .grid,
    .pair {
      grid-template-columns: 1fr;
    }
    .panel {
      padding: 15px;
    }
    .stats button {
      min-width: 85px;
    }
    nav {
      gap: 0 14px;
    }
    nav button {
      padding: 9px 0;
    }
  }
</style>
