<script lang="ts">
  import { ArrowLeft, ChevronRight, History, Undo2, X } from '@lucide/svelte'
  import { onDestroy } from 'svelte'
  import ErrorReference from './ErrorReference.svelte'
  import {
    projectRequest,
    RequestError,
    type Project,
    type TurnResult,
    type Version,
    type VersionChanges,
  } from './workspace'

  let { restored }: { restored?: (result: TurnResult) => Promise<void> } = $props()
  let project = $state<Project>()
  let dialog: HTMLDialogElement
  let entries = $state<Version[]>([])
  let selected = $state<Version>()
  let changes = $state<VersionChanges>()
  let reading = $state<AbortController>()
  let restoring = $state(false)
  let error = $state('')
  let errorId = $state<string>()
  const time = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' })

  function report(e: unknown) {
    error = e instanceof RequestError ? e.message : 'Could not reach Lumi. Please try again.'
    errorId = e instanceof RequestError ? e.traceId : undefined
  }

  function back() {
    reading?.abort()
    reading = undefined
    selected = undefined
    changes = undefined
    error = ''
  }

  onDestroy(() => reading?.abort())

  export function open(item: Project) {
    project = item
    entries = []
    dialog.showModal()
    void load()
  }

  // The list is metadata only. Read the Git diff when a version is selected.
  async function load(entry?: Version) {
    if (!project) return
    back()
    selected = entry
    const controller = new AbortController()
    reading = controller
    const { signal } = controller
    try {
      if (entry) {
        const result = await projectRequest<VersionChanges>(
          project.id,
          'versions/' + entry.version,
          undefined,
          signal,
        )
        if (!signal.aborted) changes = result
      } else {
        const result = await projectRequest<Version[]>(project.id, 'versions', undefined, signal)
        if (!signal.aborted) entries = result
      }
    } catch (e) {
      if (!signal.aborted) report(e)
    } finally {
      if (!signal.aborted) reading = undefined
    }
  }

  async function restore(entry: Version) {
    if (!project || !restored || restoring || reading) return
    restoring = true
    error = ''
    try {
      const result = await projectRequest<TurnResult>(
        project.id,
        'versions/' + entry.version + '/restore',
        { revision: project.revision },
      )
      await restored(result)
      dialog.close()
    } catch (e) {
      report(e)
    } finally {
      restoring = false
    }
  }
</script>

<dialog
  bind:this={dialog}
  aria-labelledby="versions-title"
  onclose={() => {
    if (!dialog.open) back()
  }}
  oncancel={(event) => {
    if (restoring) event.preventDefault()
  }}
>
  <div class="dialog-title" id="versions-title">
    {#if selected}
      <button
        class="back"
        title="Back to versions"
        aria-label="Back to versions"
        disabled={restoring}
        onclick={back}
      >
        <ArrowLeft size={19} />
      </button>
      Version {selected.version}
    {:else}
      <History size={20} /> Version history
    {/if}
    <button aria-label="Close" disabled={restoring} onclick={() => dialog.close()}>
      <X size={21} />
    </button>
  </div>
  {#if error}
    <p role="alert">{error}</p>
    <ErrorReference id={errorId} />
    {#if !changes}
      <button onclick={() => load(selected)}>Try again</button>
    {/if}
  {/if}
  {#if reading}
    <p role="status">{selected ? 'Loading changes…' : 'Loading versions…'}</p>
  {:else if selected}
    <strong>{selected.summary || 'Saved app'}</strong>
    <p class="meta">
      {time.format(selected.created * 1000)} · <code>{selected.commit.slice(0, 8)}</code>
    </p>
    {#if changes?.files.length}
      <details>
        <summary>
          {changes.files.length === 1 ? '1 file' : changes.files.length + ' files'} changed
        </summary>
        <ul>
          {#each changes.files as file}
            <li><code>{file}</code></li>
          {/each}
        </ul>
      </details>
    {/if}
    {#if changes?.diff}
      <pre aria-label="Code changes">{#each changes.diff.split('\n') as line}<span
            class={{
              added: line.startsWith('+'),
              removed: line.startsWith('-'),
              section: line.startsWith('@@'),
            }}>{line + '\n'}</span
          >{/each}</pre>
    {:else if !error}
      <p>No text changes to display.</p>
    {/if}
    {#if restored && selected.version !== entries[0]?.version}
      <div class="actions">
        <small>
          Restoring the code creates a new version. Your app data and chat stay in place.
        </small>
        <button class="primary" disabled={restoring} onclick={() => selected && restore(selected)}>
          <Undo2 size={16} />{restoring ? 'Restoring…' : 'Restore version ' + selected.version}
        </button>
      </div>
    {/if}
  {:else if entries.length}
    <p>
      {#if restored}
        Open a version to see what changed or bring it back.
      {:else}
        Open a version to see what changed in <strong>{project?.title}</strong>.
      {/if}
    </p>
    <ol>
      {#each entries as entry, index (entry.version)}
        <li>
          <button class="version" onclick={() => load(entry)}>
            <span>
              <small>Version {entry.version} · {time.format(entry.created * 1000)}</small>
              <strong>{entry.summary || 'Saved app'}</strong>
            </span>
            {#if index === 0}<b>Current</b>{/if}
            <ChevronRight size={17} />
          </button>
        </li>
      {/each}
    </ol>
  {:else if !error}
    <p>Saved versions will appear here when your app changes.</p>
  {/if}
</dialog>

<style>
  dialog {
    width: min(660px, 94vw);
    max-height: min(84dvh, 780px);
    overflow-wrap: anywhere;
  }
  .dialog-title {
    justify-content: flex-start;
  }
  .dialog-title .back {
    margin: 0;
    min-height: auto;
  }
  p {
    font-size: 14px;
  }
  .meta {
    font-size: 13px;
    margin: 6px 0 18px;
  }
  ol {
    margin: 18px -10px -8px;
    padding: 0;
    list-style: none;
  }
  ol > li + li {
    border-top: 1px solid var(--line);
  }
  details {
    font-size: 14px;
  }
  summary {
    cursor: pointer;
  }
  ul {
    max-height: 16dvh;
    overflow: auto;
    padding-left: 24px;
    font-size: 13px;
  }
  .version {
    width: 100%;
    text-align: left;
    padding: 14px 10px;
    border-radius: 12px;
    gap: 14px;
  }
  .version:hover {
    background: var(--hover);
  }
  .version span {
    flex: 1;
    min-width: 0;
    display: grid;
    gap: 5px;
  }
  .version strong {
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
    font-size: 15px;
  }
  .version b {
    background: light-dark(#edf7ef, #233f35);
    color: light-dark(#2a6846, #98deb3);
    border-radius: 999px;
    padding: 4px 10px;
    font-size: 12px;
  }
  pre {
    background: var(--field);
    border: 1px solid var(--line);
    border-radius: 10px;
    font-size: 13px;
    line-height: 1.6;
    overflow: auto;
    max-height: 44dvh;
    padding: 12px;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .added {
    background: light-dark(#d9f6e2, #193e31);
    color: light-dark(#185b37, #a3efbb);
  }
  .removed {
    background: light-dark(#ffe5ea, #542435);
    color: light-dark(#81132d, #ffb4c4);
  }
  .section {
    color: light-dark(#7350bb, #ceafff);
  }
  .actions {
    margin-top: 18px;
    gap: 16px;
  }
  .actions .primary {
    flex-shrink: 0;
  }
  @media (max-width: 520px) {
    .actions {
      flex-direction: column;
      align-items: stretch;
    }
    dialog {
      padding: 18px;
    }
  }
</style>
