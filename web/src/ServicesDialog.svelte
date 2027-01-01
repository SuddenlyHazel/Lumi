<script lang="ts">
  import { Activity, RefreshCw, X } from '@lucide/svelte'
  import { onDestroy } from 'svelte'
  import { projectRequest, RequestError, type Project, type Runtime } from './workspace'
  import ErrorReference from './ErrorReference.svelte'

  let { signedIn, unpublished }: { signedIn: boolean; unpublished: () => void } = $props()
  const states = {
    starting: 'Starting',
    running: 'Running',
    listening: 'Listening',
    exited: 'Exited',
    retrying: 'Retrying',
    failed: 'Failed',
    finished: 'Finished',
    active: 'Running',
    idle: 'Idle',
    stopped: 'Stopped',
    suspended: 'Sleeping',
    unavailable: 'Unavailable',
  }
  type Job = {
    name: string
    state: keyof typeof states
    supervised: boolean
    retries: number
    retryIn: number | null
    reason: 'timeout' | 'lost' | 'exit' | 'launch' | null
    exitCode: number | null
    port: number | null
    events: { at: number; state: keyof typeof states }[]
  }
  type Snapshot = {
    state: Runtime['state']
    alwaysOn: boolean
    release: string | null
    report: { generation: string; web: boolean; jobs: Job[] } | null
  }

  let dialog: HTMLDialogElement
  let project = $state<Project>()
  let published = $state(false)
  let snapshot = $state<Snapshot | null>()
  let report = $derived(snapshot?.report)
  let awake = $derived(snapshot?.state === 'active' || snapshot?.state === 'idle')
  let error = $state('')
  let errorId = $state<string>()
  let busy = $state(false)
  let confirming = $state(false)
  let timer: ReturnType<typeof setTimeout>
  let request = 0

  function close() {
    clearTimeout(timer)
    request++
  }
  onDestroy(close)

  export function open(item: Project, live = false) {
    project = item
    published = live
    snapshot = undefined
    confirming = false
    if (!dialog.open) dialog.showModal()
    void refresh()
  }

  async function refresh(change?: object, remove = false) {
    if (!project) return
    clearTimeout(timer)
    const sequence = ++request
    busy = !!change
    error = ''
    try {
      const value = await projectRequest<Snapshot | null>(
        project.id,
        remove ? 'unpublish' : 'services?published=' + published,
        change,
      )
      if (sequence !== request) return
      if (remove) {
        unpublished()
        dialog.close()
        return
      }
      snapshot = value
      if (value && !confirming && (value.state === 'active' || value.state === 'idle')) {
        timer = setTimeout(() => void refresh(), 3000)
      }
    } catch (e) {
      if (sequence !== request) return
      error = e instanceof RequestError ? e.message : 'Could not reach Lumi.'
      errorId = e instanceof RequestError ? e.traceId : undefined
      snapshot = undefined
      confirming = false
    } finally {
      if (sequence === request) busy = false
    }
  }

  function reason(job: Job) {
    switch (job.reason) {
      case 'launch':
        return 'Couldn’t start the command.'
      case 'timeout':
        return 'Port ' + job.port + ' didn’t open within 20 seconds.'
      case 'lost':
        return 'Stopped listening on port ' + job.port + '.'
      case 'exit':
        return job.exitCode !== null && job.exitCode < 0
          ? 'Last exit by signal ' + -job.exitCode + '.'
          : 'Last exit code ' + job.exitCode + '.'
      default:
        return ''
    }
  }
</script>

<dialog
  bind:this={dialog}
  aria-labelledby="services-title"
  onclose={close}
  oncancel={(e) => busy && e.preventDefault()}
>
  <div class="dialog-title" id="services-title">
    <Activity size={20} /> Services
    <button aria-label="Close" disabled={busy} onclick={() => dialog.close()}>
      <X size={20} />
    </button>
  </div>
  {#if project}
    <div class="row">
      <strong>{project.title}</strong>
      <button aria-label="Refresh services" disabled={busy || confirming} onclick={() => refresh()}>
        <RefreshCw size={16} />
      </button>
    </div>
    {#if signedIn}
      <div class="views">
        <button aria-pressed={!published} disabled={busy} onclick={() => open(project!)}>
          Draft
        </button>
        <button aria-pressed={published} disabled={busy} onclick={() => open(project!, true)}>
          Published app
        </button>
      </div>
    {/if}
    {#if error}
      <p role="alert">{error} <button onclick={() => refresh()}>Try again</button></p>
      <ErrorReference id={errorId} />
    {:else if snapshot === undefined}
      <p role="status">Checking services…</p>
    {:else if !snapshot}
      <p>This app isn’t published.</p>
    {:else if confirming}
      <p>
        Unpublish this app? People will lose access and forwarded ports will close. Lumi keeps the
        disk and records.
      </p>
      <div class="row">
        <button
          disabled={busy}
          onclick={() => {
            confirming = false
            void refresh()
          }}
        >
          Cancel
        </button>
        <button
          class="primary"
          disabled={busy}
          onclick={() => refresh({ revision: project!.revision, release: snapshot?.release }, true)}
        >
          Confirm unpublish
        </button>
      </div>
    {:else}
      <section>
        <div class="row">Virtual machine <strong>{states[snapshot.state]}</strong></div>
        {#if awake}
          <div class="row">
            Web server <strong>
              {report ? (report.web ? 'Listening on 8080' : 'Unavailable') : 'Status unavailable'}
            </strong>
          </div>
        {:else}
          <p>
            Services are {snapshot.state === 'suspended'
              ? 'paused while this app sleeps'
              : 'offline'}.
          </p>
        {/if}
        {#if published}
          <label>
            <input
              type="checkbox"
              role="switch"
              checked={snapshot.alwaysOn}
              disabled={busy}
              onchange={() =>
                refresh({
                  action: 'keepRunning',
                  release: snapshot?.release,
                  enabled: !snapshot?.alwaysOn,
                })}
            />
            Keep running when idle
          </label>
          <p>Start this copy with Lumi and reserve one VM slot, even when nobody is connected.</p>
        {/if}
      </section>
      {#if report}
        <h3>Background jobs</h3>
        {#each report.jobs as job (job.name)}
          <section class={{ failed: job.state === 'failed' }}>
            <div class="row">
              <strong>{job.name}</strong>
              <span>{states[job.state]}{job.state === 'listening' ? ' on ' + job.port : ''}</span>
            </div>
            <p>
              {reason(job)}
              {#if job.supervised}
                {job.retries} of 3 retries used.
                {#if job.retryIn !== null}Next try in {Math.ceil(job.retryIn)}s.{/if}
              {:else}
                Runs once per server start.
              {/if}
            </p>
            <div class="row">
              <details>
                <summary>Recent activity</summary>
                {#each job.events as event}
                  <p>{new Date(event.at * 1000).toLocaleTimeString()} · {states[event.state]}</p>
                {/each}
              </details>
              {#if job.supervised && job.state === 'failed'}
                <button
                  class="primary"
                  disabled={busy}
                  onclick={() =>
                    refresh({
                      action: 'retry',
                      name: job.name,
                      generation: report!.generation,
                      release: snapshot?.release,
                    })}
                >
                  Retry
                </button>
              {/if}
            </div>
          </section>
        {:else}
          <p>There are no background jobs.</p>
        {/each}
      {/if}
      {#if published}
        <button
          class="remove"
          disabled={busy}
          onclick={() => {
            clearTimeout(timer)
            confirming = true
          }}
        >
          Unpublish
        </button>
      {/if}
    {/if}
  {/if}
</dialog>

<style>
  dialog {
    width: min(480px, 94vw);
    max-height: 90dvh;
    overflow-wrap: anywhere;
    padding: clamp(18px, 4vw, 26px);
  }
  .row,
  .views,
  label {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .row {
    justify-content: space-between;
    font-size: 15px;
    margin: 10px 0;
  }
  .views {
    background: var(--subtle);
    padding: 4px;
    border-radius: 12px;
    margin: 16px 0;
  }
  .views button {
    flex: 1;
    padding: 8px;
    border-radius: 9px;
    color: var(--muted);
    font-size: 14px;
  }
  .views [aria-pressed='true'] {
    background: var(--panel);
    color: var(--ink);
    box-shadow: 0 1px 4px var(--shadow);
  }
  h3 {
    font-size: 16px;
    margin: 20px 0 4px;
  }
  section {
    border-top: 1px solid var(--line);
    padding: 6px 0;
  }
  label {
    font-weight: 600;
    margin-top: 14px;
    cursor: pointer;
  }
  input {
    accent-color: var(--accent);
    width: 18px;
    height: 18px;
    margin: 0;
  }
  p,
  details {
    font-size: 14px;
    color: var(--muted);
    margin-top: 6px;
    line-height: 1.5;
  }
  summary {
    cursor: pointer;
    color: var(--ink);
  }
  .failed span,
  .remove {
    color: var(--accent);
    font-weight: 600;
  }
  .remove {
    margin-top: 18px;
  }
</style>
