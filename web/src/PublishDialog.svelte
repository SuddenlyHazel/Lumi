<script lang="ts">
  import { Check, Copy, ExternalLink, Upload, X } from '@lucide/svelte'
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

  let { project, app, services }: { services: () => void; project: Project; app: AppState } =
    $props()
  type Publication = PublishedApp & { active: boolean }
  let dialog: HTMLDialogElement
  let publication = $state<Publication | null>()
  let forwards = $state<HostForward[]>([])
  let confirming = $state(false)
  let pending = $state<'publish' | 'unpublish'>()
  let copied = $state<'done' | 'manual'>()
  let error = $state('')
  let errorId = $state<string>()
  let requestId = 0
  const live = $derived(publication?.active ? publication : undefined)
  const link = $derived(live ? publishedLink(live.id) : '')
  const current = $derived(live && live.version === app.version && live.title === project.title)
  const date = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium' })

  function report(e: unknown) {
    error =
      e instanceof RequestError
        ? e.message
        : 'Could not reach Lumi. Reopen Publish to check the latest version.'
    errorId = e instanceof RequestError ? e.traceId : undefined
  }

  export async function open() {
    const id = ++requestId
    publication = undefined
    copied = undefined
    confirming = false
    error = ''
    if (!dialog.open) dialog.showModal()
    try {
      const [result, ports] = await Promise.all([
        projectRequest<Publication | null>(project.id, 'publication'),
        projectRequest<HostForward[]>(project.id, 'forwards'),
      ])
      if (requestId === id) {
        publication = result
        forwards = ports
      }
    } catch (e) {
      if (requestId === id) report(e)
    }
  }

  async function change(action: 'publish' | 'unpublish') {
    if (pending) return
    pending = action
    copied = undefined
    error = ''
    try {
      publication = await projectRequest<Publication>(project.id, action, {
        revision: project.revision,
      })
      confirming = false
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

<dialog
  bind:this={dialog}
  aria-labelledby="publish-title"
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
  {:else if confirming && live}
    <p>
      Unpublish <strong>{live.title}</strong>? People will lose access and the app will disappear
      from Published apps. Lumi will close any forwarded ports. Publishing again brings back the
      same link and records.
    </p>
    <div class="actions">
      <button
        disabled={!!pending}
        onclick={() => {
          confirming = false
          error = ''
        }}
      >
        Cancel
      </button>
      <button class="primary" disabled={!!pending} onclick={() => change('unpublish')}>
        {pending ? 'Unpublishing…' : 'Confirm unpublish'}
      </button>
    </div>
  {:else}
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
      {#if current}
        <p>
          Everyone signed in to Lumi can use this version. Edits stay private until you publish
          again.
        </p>
      {:else if app.ready && app.version}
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
    {#if app.ready && app.version && forwards.length}
      <section aria-label="Forwarded ports">
        <strong>Connections without Lumi sign-in</strong>
        <p>
          Publishing this version opens these ports on the server. Anyone who can reach them can
          connect directly. The app handles access.
        </p>
        {#each forwards as forward}
          <code>{forward.service} · {forward.protocol.toUpperCase()} {forward.listen}</code>
        {/each}
      </section>
    {/if}
    {#if !app.ready || !app.version}
      <p>Finish setting up your app before publishing a new version.</p>
    {/if}
    {#if pending === 'publish'}
      <p role="status">Starting the published app. This can take a minute.</p>
    {/if}
    <div class="actions">
      {#if live}
        <button
          class="remove"
          disabled={!!pending}
          onclick={() => {
            confirming = true
            error = ''
          }}
        >
          Unpublish
        </button>
      {/if}
      {#if app.ready && app.version}
        <button disabled={!!pending} class="primary" onclick={() => change('publish')}>
          {pending
            ? 'Publishing…'
            : current
              ? 'Republish version ' + app.version
              : live
                ? 'Publish update'
                : 'Publish version ' + app.version}
        </button>
      {/if}
    </div>
  {/if}
  {#if error}
    <p role="alert">
      {error}
      {#if publication === undefined}<button onclick={open}>Try again</button>{/if}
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
  code {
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
