<script lang="ts">
  import { onDestroy } from 'svelte'
  import { ChevronRight, Network, RefreshCw, X } from '@lucide/svelte'
  import ErrorReference from './ErrorReference.svelte'
  import PortPolicyEditor from './PortPolicyEditor.svelte'
  import PortReview from './PortReview.svelte'
  import {
    request,
    RequestError,
    type HostForward,
    type PortPolicy,
    type PortRecord,
  } from './workspace'

  type Service = { protocol: 'tcp' | 'udp'; port: number }
  type Link = Service & { project: string; service: string }
  type App = {
    id: string
    project: string
    title: string
    published: boolean
    active: boolean
    state: 'running' | 'sleeping' | 'stopped' | 'unpublished'
    imports: Record<string, Link>
    exports: Record<string, Service>
    forwards: (HostForward & { listening?: boolean })[]
    listening: boolean
    tcp: number
    udp: number
    drops: number
    wakeMs: number | null
    error: string | null
  }

  let { local }: { local: boolean } = $props()
  const count = new Intl.NumberFormat()
  const clock = new Intl.DateTimeFormat(undefined, { timeStyle: 'medium' })
  const states = {
    running: 'Running',
    sleeping: 'Sleeping',
    stopped: 'Stopped',
    unpublished: 'Unpublished',
  }
  let dialog: HTMLDialogElement
  let body: HTMLDivElement
  let apps = $state<App[]>()
  let operator = $state(false)
  let operatorConfigured = $state(false)
  let policy = $state<PortPolicy | null>()
  let autoAccept = $state(false)
  let requests = $state<PortRecord[]>([])
  let updated = $state('')
  let failure = $state<{ traceId?: string }>()
  let refreshing = $state(false)
  let controller: AbortController | undefined
  let timer: number

  const totals = $derived([
    ['TCP connections', apps?.reduce((sum, app) => sum + app.tcp, 0) ?? 0],
    ['UDP conversations', apps?.reduce((sum, app) => sum + app.udp, 0) ?? 0],
    ['Dropped packets', apps?.reduce((sum, app) => sum + app.drops, 0) ?? 0],
  ] as const)
  const groups = $derived([group(false, 'Drafts'), group(true, 'Published apps')])

  function group(published: boolean, label: string) {
    // Imports refer to the original project in both environments. Never show
    // a draft as the destination when a publication is missing.
    const scope = apps?.filter((app) => app.published === published) ?? []
    const projects = new Map(scope.map((app) => [app.project, app]))
    const items = scope
      .map((app) => {
        const services = Object.entries(app.exports)
        const links = Object.entries(app.imports).map(([alias, link]) => {
          const target = projects.get(link.project)
          let problem: string | undefined
          if (!target?.active) problem = published ? 'Not published' : 'App unavailable'
          else if (target.id === app.id) problem = 'Select a different app'
          else if (target.exports[link.service]?.protocol !== link.protocol)
            problem = 'Service unavailable'
          else if (target.state === 'stopped') problem = 'Stopped'
          return { alias, link, target, problem }
        })
        return { app, services, links }
      })
      .filter(
        ({ app, links, services }) =>
          links.length || services.length || app.tcp || app.udp || app.drops || app.error,
      )
    return { label, items }
  }

  async function refresh() {
    if (!dialog.open || refreshing) return
    const signal = (controller = new AbortController()).signal
    refreshing = true
    try {
      const data = await request<{
        apps: App[]
        operator: boolean
        operatorConfigured: boolean
        portPolicy: PortPolicy | null
        autoAccept: boolean
        requests: PortRecord[]
      }>('network', undefined, signal)
      if (signal.aborted) return
      apps = data.apps
      requests = data.requests ?? []
      operator = data.operator ?? false
      operatorConfigured = data.operatorConfigured ?? operator
      policy = data.portPolicy
      autoAccept = data.autoAccept
      updated = clock.format(new Date())
      failure = undefined
    } catch (error) {
      if (signal.aborted) return
      failure = { traceId: error instanceof RequestError ? error.traceId : undefined }
    } finally {
      if (!signal.aborted) refreshing = false
    }
  }

  async function reviewed() {
    controller?.abort()
    refreshing = false
    await refresh()
  }

  export function open() {
    dialog.showModal()
    body.scrollTop = 0
    void refresh()
    timer = window.setInterval(() => {
      if (!document.hidden) void refresh()
    }, 5000)
  }

  function reset() {
    clearInterval(timer)
    controller?.abort()
    refreshing = false
    apps = undefined
    requests = []
    operator = false
    policy = null
    autoAccept = false
    failure = undefined
  }
  onDestroy(reset)
</script>

<dialog bind:this={dialog} aria-label="Network" onclose={reset}>
  <div class="dialog-title">
    <Network size={20} />Network
    <button class="refresh" disabled={refreshing} onclick={refresh}>
      <RefreshCw size={15} />Refresh
    </button>
    <button aria-label="Close" onclick={() => dialog.close()}><X size={20} /></button>
  </div>
  <div class="body" bind:this={body}>
    {#if failure}
      <p role="alert">
        Couldn’t refresh the network. <button disabled={refreshing} onclick={refresh}>
          Try again
        </button>
      </p>
      <ErrorReference id={failure.traceId} />
    {/if}
    {#if operator && policy}
      {#key policy.revision}
        <PortPolicyEditor {policy} {reviewed} />
      {/key}
    {/if}
    {#if requests.length}
      <section aria-label="Port requests">
        <h2>Port requests</h2>
        <p>
          {operator
            ? 'These connections bypass Lumi sign-in. The service must handle access itself.'
            : autoAccept
              ? 'New requests are accepted automatically when the port is available. Only published apps can receive connections here.'
              : 'A server operator decides which ports to open. Only published apps can receive connections here.'}
        </p>
        {#if !operatorConfigured && requests.some((item) => item.status === 'pending' && item.automatic !== 'queued')}
          <p class="warning">
            Nobody can review requests yet. Ask the person running Lumi to set <code>
              LUMI_NETWORK_OPERATORS
            </code> on the server.
          </p>
        {/if}
        {#each requests as item (item.id + ':' + item.status)}
          <PortReview {item} {operator} {reviewed} />
        {/each}
      </section>
    {/if}
    {#if !apps}
      {#if !failure}<p role="status">Loading network…</p>{/if}
    {:else if !groups.some((group) => group.items.length)}
      {#if !requests.length}
        <div class="empty">
          <h2>No services yet</h2>
          <p>Ask Lumi to connect two apps. You’ll see the services they share here.</p>
        </div>
      {/if}
    {:else}
      <p>
        {#if local}
          Drafts in this workspace can connect to each other without internet access.
        {:else}
          Your drafts can connect to each other. Published apps can also accept direct connections
          on ports set up by the server operator.
        {/if}
        Sleeping apps wake when traffic arrives.
      </p>
      <dl class="totals">
        {#each totals as [label, value]}
          <div>
            <dt>{label}</dt>
            <dd class={{ warning: label === 'Dropped packets' && value > 0 }}>
              {count.format(value)}
            </dd>
          </div>
        {/each}
      </dl>
      <small>{failure ? 'Last updated' : 'Updated'} {updated} · Refreshes every 5s</small>

      {#each groups as { label, items }}
        {#if items.length}
          <section aria-label={label}>
            <h2>{label}</h2>
            {#each items as { app, services, links } (app.id)}
              <details>
                <summary>
                  <ChevronRight size={16} />
                  <span class="app">
                    <strong>{app.title}</strong>
                    {#if app.error}
                      <small class="warning">{app.error}</small>
                    {:else if links.some((link) => link.problem)}
                      <small class="warning">Check linked services</small>
                    {:else if links.length}
                      <small>
                        Uses {[...new Set(links.map(({ target }) => target?.title))].join(', ')}
                      </small>
                    {:else if services.length}
                      <small>Offers {services.map(([name]) => name).join(', ')}</small>
                    {/if}
                  </span>
                  <span class="health">
                    <span class={{ state: true, running: app.state === 'running' }}>
                      {states[app.state]}
                    </span>
                    {#if app.drops}
                      <small class="warning">
                        {count.format(app.drops)} dropped {app.drops === 1 ? 'packet' : 'packets'}
                      </small>
                    {/if}
                  </span>
                </summary>
                <div class="stats">
                  {#if app.state === 'stopped'}
                    <p>Start this app to let other apps reach it again.</p>
                  {:else if app.state === 'unpublished'}
                    <p>Publish this app again to make its services available.</p>
                  {/if}
                  {#if services.length}
                    <h3>Offers</h3>
                    <dl>
                      {#each services as [name, service]}
                        <dt>{name}</dt>
                        <dd>{service.protocol.toUpperCase()} · Port {service.port}</dd>
                      {/each}
                    </dl>
                  {/if}
                  {#if app.forwards?.length}
                    <h3>Forwarded ports</h3>
                    {#if !app.published}
                      <p>These ports open when you publish this version.</p>
                    {:else if app.listening}
                      <p>These connections bypass Lumi sign-in.</p>
                    {:else}
                      <p class="warning">These ports are closed.</p>
                    {/if}
                    <dl>
                      {#each app.forwards as forward}
                        <dt>{forward.service}</dt>
                        <dd>
                          {forward.protocol.toUpperCase()} · <code>{forward.listen}</code>
                          {#if app.published && app.listening && forward.listening === false}
                            <small class="warning">Closed</small>
                          {/if}
                        </dd>
                      {/each}
                    </dl>
                  {/if}
                  {#if links.length}
                    <h3>Uses</h3>
                    <dl>
                      {#each links as { alias, link, target, problem }}
                        <dt>
                          {target?.title ?? 'Unknown app'} · {link.service}
                          {#if problem}<small class="warning">{problem}</small>{/if}
                        </dt>
                        <dd>
                          {link.protocol.toUpperCase()} · <code>{alias}.lumi:{link.port}</code>
                        </dd>
                      {/each}
                    </dl>
                  {/if}
                  {#if services.length || app.tcp || app.udp || app.drops}
                    <h3>Traffic</h3>
                    <p>
                      {count.format(app.tcp)} TCP {app.tcp === 1 ? 'connection' : 'connections'} ·
                      {count.format(app.udp)} UDP {app.udp === 1 ? 'conversation' : 'conversations'} ·
                      {count.format(app.drops)} dropped {app.drops === 1 ? 'packet' : 'packets'}
                    </p>
                  {/if}
                  {#if app.wakeMs !== null}
                    <p>Last wake-up took {count.format(app.wakeMs)} ms.</p>
                  {/if}
                  <small>App ID <code>{app.id}</code></small>
                  {#if app.published}<small>Project ID <code>{app.project}</code></small>{/if}
                </div>
              </details>
            {/each}
          </section>
        {/if}
      {/each}
    {/if}
  </div>
</dialog>

<style>
  dialog {
    width: min(650px, 94vw);
    max-height: 88dvh;
    padding: 0;
    font-size: 14px;
    font-variant-numeric: tabular-nums;
    overflow-wrap: anywhere;
  }
  dialog[open] {
    display: flex;
    flex-direction: column;
  }
  .dialog-title {
    justify-content: flex-start;
    padding: 16px 20px 12px;
    margin: 0;
    border-bottom: 1px solid var(--line);
  }
  .dialog-title button {
    margin-left: 0;
    border-radius: 9px;
    min-height: 36px;
  }
  .dialog-title .refresh {
    margin-left: auto;
    font-size: 14px;
    gap: 6px;
  }
  .dialog-title button:enabled:hover,
  summary:hover {
    color: var(--accent);
  }
  .body {
    overflow-y: auto;
    padding: 16px 24px 20px;
  }
  .totals,
  .empty {
    padding: 15px 18px;
    border-radius: 15px;
    background: var(--subtle);
    margin: 0;
  }
  .totals {
    margin: 14px 0 8px;
    grid-template-columns: repeat(3, 1fr);
  }
  .totals dt,
  small {
    font-size: 13px;
    color: var(--muted);
  }
  .totals dt {
    font-weight: 500;
  }
  .totals dd {
    text-align: left;
    font-size: 22px;
    font-weight: 650;
    letter-spacing: -0.03em;
  }
  .warning {
    color: light-dark(#a21a34, #ffa0ac);
  }
  h2 {
    font-size: 17px;
    letter-spacing: -0.02em;
    margin: 20px 0 8px;
  }
  section:first-child h2,
  .empty h2 {
    margin-top: 0;
  }
  details {
    border-top: 1px solid var(--line);
  }
  summary {
    display: flex;
    align-items: center;
    gap: 10px;
    padding-block: 12px;
    cursor: pointer;
    list-style: none;
  }
  summary::-webkit-details-marker {
    display: none;
  }
  summary :global(svg) {
    flex-shrink: 0;
  }
  details[open] summary :global(svg) {
    transform: rotate(90deg);
  }
  .app {
    flex: 1;
    min-width: 0;
  }
  details small {
    display: block;
    margin-top: 2px;
  }
  .health {
    max-width: 42%;
    text-align: right;
  }
  .state {
    font-weight: 600;
    font-size: 13px;
    color: var(--muted);
  }
  .running {
    color: light-dark(#237252, #80d6a8);
  }
  .stats {
    padding: 0 0 14px 26px;
  }
  .stats h3 {
    font-size: 14px;
    margin: 10px 0 4px;
  }
  .stats > :first-child {
    margin-top: 0;
  }
  .stats dl {
    margin: 0;
    grid-template-columns: 1fr 1fr;
    gap: 8px;
  }
  .stats dt {
    font-weight: 500;
  }
  .stats dd {
    color: var(--muted);
  }
  .stats > small {
    margin-top: 8px;
  }
  code {
    font-size: 0.92em;
    user-select: all;
  }
  @media (max-width: 520px) {
    .dialog-title {
      padding: 10px 12px;
      gap: 5px;
    }
    .body {
      padding: 14px;
    }
    .totals {
      padding: 12px;
      grid-template-columns: 1fr;
      gap: 4px;
    }
    .totals > div {
      display: flex;
      justify-content: space-between;
      align-items: center;
    }
    .totals dd {
      font-size: 17px;
    }
    .stats {
      padding-left: 0;
    }
    .stats dl {
      grid-template-columns: minmax(0, 1fr);
      gap: 4px;
    }
    .stats dd {
      text-align: left;
      margin-bottom: 6px;
    }
  }
</style>
