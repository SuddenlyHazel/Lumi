<script lang="ts">
  import { Check, Copy, ExternalLink, Upload, X } from '@lucide/svelte'
  import { onDestroy } from 'svelte'
  import Attempt, { type Deployment } from './Deployment.svelte'
  import ErrorReference from './ErrorReference.svelte'
  import {
    projectRequest,
    publishedLink,
    RequestError,
    type AppState,
    type HostForward,
    type Project,
    type PublishedApp,
  } from './workspace'

  let {
    project,
    app,
    services,
    fix,
    remaining,
  }: {
    services: () => void
    project: Project
    app: AppState
    fix?: (prompt: string) => void
    remaining: number
  } = $props()
  type Publication = PublishedApp & { active: boolean; release: string }
  type Release = {
    id: string
    version: number
    releaseCommit: string
    publishedAt: number
    network: boolean
    current: boolean
  }
  let dialog: HTMLDialogElement
  let publication = $state<Publication | null>()
  let forwards = $state<HostForward[]>([])
  let rollbackForwards = $state<HostForward[]>()
  let releases = $state<Release[]>([])
  let attempts = $state<Deployment[]>([])
  let confirming = $state<'unpublish' | Release>()
  let pending = $state<'deployments' | 'unpublish'>()
  let copied = $state<'done' | 'manual'>()
  let error = $state('')
  let errorId = $state<string>()
  let reading: AbortController | undefined
  let poll: ReturnType<typeof setTimeout>
  const target = $derived(confirming !== 'unpublish' ? confirming : undefined)
  const latest = $derived(attempts[0])
  const running = $derived(latest?.status === 'running')
  const busy = $derived(!!pending || running)
  const live = $derived(publication?.active ? publication : undefined)
  const link = $derived(live ? publishedLink(live.id) : '')
  const current = $derived(live && live.version === app.version && live.title === project.title)
  const date = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' })

  function stopReading() {
    clearTimeout(poll)
    reading?.abort()
    attempts = []
  }
  onDestroy(stopReading)

  function openChat(prompt: string) {
    dialog.close()
    fix?.(prompt)
  }

  function report(e: unknown) {
    error =
      e instanceof RequestError
        ? e.message
        : 'Could not reach Lumi. Reopen Publish to check the latest version.'
    errorId = e instanceof RequestError ? e.traceId : undefined
  }

  export function open() {
    stopReading()
    publication = undefined
    copied = undefined
    confirming = undefined
    error = ''
    if (!dialog.open) dialog.showModal()
    void refresh()
  }

  async function refresh() {
    const controller = new AbortController()
    reading = controller
    const { signal } = controller
    const get = <T,>(path: string) => projectRequest<T>(project.id, path, undefined, signal)
    try {
      const history = await get<Deployment[]>('deployments')
      if (signal.aborted) return
      // Read the accepted release after the final status, so a quick update
      // can never leave the old version on screen after reporting success.
      if (publication === undefined || history[0]?.status !== 'running') {
        const [result, ports, saved] = await Promise.all([
          get<Publication | null>('publication'),
          get<HostForward[]>('forwards'),
          get<Release[]>('releases'),
        ])
        if (signal.aborted) return
        publication = result
        forwards = ports
        releases = saved
      }
      attempts = history
      error = ''
    } catch (e) {
      if (!signal.aborted) report(e)
    }
    if (!signal.aborted && running) poll = setTimeout(refresh, 1000)
  }

  function cancel() {
    reading?.abort()
    confirming = undefined
    error = ''
  }

  async function review(release: Release) {
    confirming = release
    rollbackForwards = undefined
    error = ''
    const controller = new AbortController()
    reading = controller
    const { signal } = controller
    try {
      const ports = await projectRequest<HostForward[]>(
        project.id,
        'forwards?rollbackId=' + encodeURIComponent(release.id),
        undefined,
        signal,
      )
      if (!signal.aborted) rollbackForwards = ports
    } catch (e) {
      if (!signal.aborted) report(e)
    }
  }

  async function change(action: 'deployments' | 'unpublish', rollbackId?: string) {
    if (busy) return
    pending = action
    copied = undefined
    error = ''
    try {
      await projectRequest(project.id, action, {
        revision: project.revision,
        release: live?.release ?? 'unpublished',
        rollbackId,
      })
      // After acceptance the owner can leave, even if the next read stalls.
      // Clear the old actions until we can show the server's latest status.
      open()
    } catch (e) {
      report(e)
    } finally {
      pending = undefined
    }
  }

  async function copy() {
    try {
      await navigator.clipboard.writeText(new URL(link, location.origin).href)
      copied = 'done'
    } catch {
      copied = 'manual'
    }
  }
</script>

{#snippet connections(ports: HostForward[])}
  <section aria-label="Forwarded ports">
    <strong>Connections without Lumi sign-in</strong>
    <p>
      With the current approvals, this release opens these ports on the server. Anyone who can reach
      them can connect directly. The app handles access. The operator can change approvals.
    </p>
    {#each ports as port}
      <code>{port.service} · {port.protocol.toUpperCase()} {port.listen}</code>
    {/each}
  </section>
{/snippet}

<dialog
  bind:this={dialog}
  aria-labelledby="publish-title"
  onclose={() => {
    if (!dialog.open) stopReading()
  }}
  oncancel={(event) => {
    if (pending) event.preventDefault()
  }}
>
  <div class="dialog-title" id="publish-title">
    <Upload size={20} /> Publish app
    <button aria-label="Close" disabled={!!pending} onclick={() => dialog.close()}>
      <X size={21} />
    </button>
  </div>

  {#if publication === undefined}
    {#if !error}<p role="status">Checking published version…</p>{/if}
  {:else if confirming === 'unpublish' && live}
    <p>
      Unpublish <strong>{live.title}</strong>? People will lose access and the app will disappear
      from Published apps. Lumi will close any forwarded ports. Publishing again brings back the
      same link and records.
    </p>
    <div class="actions">
      <button disabled={busy} onclick={cancel}>Cancel</button>
      <button class="primary" disabled={!!pending} onclick={() => change('unpublish')}>
        {pending ? 'Unpublishing…' : 'Confirm unpublish'}
      </button>
    </div>
  {:else if target}
    <strong>Roll back to version {target.version}?</strong>
    <small>
      {date.format(target.publishedAt * 1000)} · <code>{target.releaseCommit.slice(0, 8)}</code>
    </small>
    <p>
      Lumi will restart the published app using these saved files without rebuilding. Your draft and
      the app’s link stay the same.
    </p>
    <p>
      The app keeps its current data. Rolling back won’t undo database changes. Make sure the older
      version can use that data.
    </p>
    <p>Network access will be {target.network ? 'on' : 'off'}.</p>
    {#if !rollbackForwards}
      {#if !error}<p role="status">Checking forwarded ports…</p>{/if}
    {:else if rollbackForwards.length}
      {@render connections(rollbackForwards)}
    {:else}
      <p>No ports are currently approved for this release.</p>
    {/if}
    <div class="actions">
      <button disabled={busy} onclick={cancel}>Cancel</button>
      <button
        class="primary"
        disabled={busy || !rollbackForwards}
        onclick={() => change('deployments', target!.id)}
      >
        Confirm rollback
      </button>
    </div>
  {:else}
    {#if latest}
      {#key latest.id}
        <Attempt
          item={latest}
          expanded={latest.status !== 'succeeded'}
          projectId={project.id}
          fix={fix && !busy ? openChat : undefined}
          {remaining}
        />
      {/key}
    {/if}
    {#if live}
      <div class="release">
        <div role="status">
          <strong>{live.title}</strong>
          <small>Published version {live.version} · {date.format(live.publishedAt * 1000)}</small>
        </div>
        <div class="links">
          <a href={link} rel="noopener" target="_blank" referrerpolicy="origin">
            <ExternalLink size={16} />Open published app
          </a>
          <button onclick={copy}>
            {#if copied === 'done'}<Check size={16} />Copied{:else}<Copy size={16} />Copy link{/if}
          </button>
        </div>
        {#if copied === 'manual'}
          <p>Copy this link to share the app.</p>
          <code>{new URL(link, location.origin).href}</code>
        {/if}
      </div>
      <button
        disabled={!!pending}
        onclick={() => {
          dialog.close()
          services()
        }}
      >
        View services
      </button>
      {#if current && !running}
        <p>Edits stay private until you publish again.</p>
      {:else if !running && app.ready && app.version}
        <p>
          Publish version {app.version}{#if live.title !== project.title}
            as <strong>{project.title}</strong>{/if} for everyone signed in to Lumi. The link and published
          records stay the same.
        </p>
      {/if}
    {:else}
      <strong>{project.title}</strong>
      {#if publication}
        <p role="status">
          This app is unpublished. Publishing again restores its link and saved records for everyone
          signed in to Lumi.
        </p>
      {:else}
        <p>
          Everyone signed in to Lumi can open this app from Published apps. Only you can edit the
          draft.
        </p>
        <p>
          The app starts with empty storage. Your chat, test records and saved connections stay
          private. Everyone using the app can read and change records in Lumi’s built-in storage.
        </p>
      {/if}
    {/if}
    {#if !running && app.ready && app.version && forwards.length}
      {@render connections(forwards)}
    {/if}
    {#if !app.ready || !app.version}
      <p>Finish setting up your app before publishing a new version.</p>
    {/if}
    <div class="actions">
      {#if live}
        <button
          class="remove"
          disabled={busy}
          onclick={() => {
            confirming = 'unpublish'
            error = ''
          }}
        >
          Unpublish
        </button>
      {/if}
      {#if app.ready && app.version}
        <button disabled={busy} class="primary" onclick={() => change('deployments')}>
          {current
            ? 'Republish version ' + app.version
            : live
              ? 'Publish update'
              : 'Publish version ' + app.version}
        </button>
      {/if}
    </div>
    {#if releases.length}
      <details>
        <summary>Release history</summary>
        {#each releases as release (release.id)}
          <div class="actions">
            <div>
              Version {release.version} · <code>{release.releaseCommit.slice(0, 8)}</code>
              <small>{date.format(release.publishedAt * 1000)}</small>
            </div>
            {#if release.current && live}
              <strong>Current</strong>
            {:else if live}
              <button disabled={busy} onclick={() => review(release)}> Roll back </button>
            {/if}
          </div>
        {/each}
      </details>
    {/if}
    {#if attempts.length > 1}
      <details>
        <summary>Deployment history</summary>
        {#each attempts.slice(1) as item (item.id)}
          <Attempt
            {item}
            expanded={false}
            projectId={project.id}
            fix={fix && !busy ? openChat : undefined}
            {remaining}
          />
        {/each}
      </details>
    {/if}
  {/if}
  {#if error}
    <p role="alert">
      {error}
      <button onclick={open}>Refresh</button>
    </p>
    <ErrorReference id={errorId} />
  {/if}
</dialog>

<style>
  dialog {
    width: min(480px, 94vw);
    padding: clamp(18px, 4vw, 26px);
    overflow-wrap: anywhere;
    max-height: 90dvh;
  }
  p {
    font-size: 15px;
    margin-top: 12px;
  }
  section {
    border-left: 3px solid var(--accent);
    margin-top: 18px;
    padding-left: 12px;
    font-size: 14px;
  }
  section p {
    margin-top: 4px;
    font-size: inherit;
  }
  .release {
    background: var(--subtle);
    border: 1px solid var(--line);
    border-radius: 14px;
    padding: 16px;
    margin-bottom: 16px;
  }
  small {
    display: block;
    margin-top: 4px;
  }
  details {
    margin-top: 16px;
    font-size: 14px;
  }
  summary {
    cursor: pointer;
    font-weight: 620;
  }
  .links {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    column-gap: 16px;
    margin-top: 12px;
    padding-top: 10px;
    border-top: 1px solid var(--line);
  }
  .links button,
  .links a {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    min-height: 36px;
    font-size: 14px;
    font-weight: 630;
    color: inherit;
    text-decoration: none;
  }
  .links a {
    color: var(--accent);
  }
  .links a:hover,
  button:not(.primary):enabled:hover {
    text-decoration: underline;
  }
  .release code,
  section code {
    display: block;
    user-select: all;
    margin-top: 6px;
  }
  .actions {
    margin-top: 20px;
    flex-wrap: wrap;
  }
  .actions .primary {
    margin-left: auto;
  }
  .actions button:not(.primary) {
    font-size: 14px;
    min-height: 40px;
  }
  .remove {
    color: var(--accent);
  }
  button:disabled {
    opacity: 0.65;
  }
  @media (max-width: 400px) {
    .release {
      padding: 12px;
    }
    .links button,
    .links a {
      font-size: 13px;
      gap: 6px;
    }
  }
</style>
