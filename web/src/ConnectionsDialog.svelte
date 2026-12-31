<script lang="ts">
  import { tick } from 'svelte'
  import { KeyRound, Plug, Plus, Trash2, X } from '@lucide/svelte'
  import ErrorReference from './ErrorReference.svelte'
  import {
    request,
    RequestError,
    writeConnection,
    type Connection,
    type ConnectionRequest,
    type Project,
  } from './workspace'

  let {
    project,
    changed,
    network,
    local,
  }: {
    project?: Project
    changed?: () => Promise<void>
    network?: boolean
    local: boolean
  } = $props()

  let dialog: HTMLDialogElement
  let connections = $state<Connection[]>([])
  let view = $state<'list' | 'add' | 'replace' | 'delete'>('list')
  let selected = $state<Connection>()
  let host = $state('')
  let customName = $state<string>()
  const name = $derived(customName ?? suggestName(host))
  let error = $state('')
  let errorId = $state<string>()
  let notice = $state('')
  let busy = $state(false)
  let loading = $state(false)
  let suggested = $state<ConnectionRequest>()
  const path = $derived(project ? 'projects/' + project.id + '/connections' : 'connections')
  const shown = $derived(
    suggested
      ? connections.filter((item) => item.name === suggested?.name && item.host === suggested?.host)
      : connections,
  )
  let revision = 0

  function report(e: unknown) {
    error = e instanceof RequestError ? e.message : 'Could not reach Lumi. Please try again.'
    errorId = e instanceof RequestError ? e.traceId : undefined
  }

  function reset() {
    revision++
    view = 'list'
    selected = undefined
    suggested = undefined
    customName = undefined
    host = error = notice = ''
    errorId = undefined
    dialog.scrollTop = 0
  }

  async function load() {
    const id = revision
    loading = true
    try {
      const items = await request<Connection[]>(path)
      if (id === revision) connections = items
    } catch (e) {
      if (id === revision) report(e)
    } finally {
      if (id === revision) loading = false
    }
  }

  export async function open(suggestion?: ConnectionRequest) {
    reset()
    const id = revision
    connections = []
    dialog.showModal()
    await load()
    if (id !== revision || !dialog.open || error || !suggestion) return
    suggested = suggestion
    const existing = connections.find((item) => item.name === suggestion.name)
    if (!existing) {
      await edit('add')
    } else if (existing.host !== suggestion.host) {
      error =
        'That name already belongs to a different service. Create a new connection with a different name.'
    } else if (existing.enabled) {
      notice = 'Already connected. You can ask Lumi to continue.'
    }
  }

  async function edit(next: 'add' | 'replace' | 'delete', item?: Connection) {
    selected = item
    view = next
    error = notice = ''
    host = item?.host ?? suggested?.host ?? ''
    customName = item?.name ?? suggested?.name
    await tick()
    dialog.scrollTop = 0
    dialog.querySelector<HTMLInputElement>('input')?.focus()
  }

  function normalize(value: string) {
    return value
      .trim()
      .toLowerCase()
      .replace(/^https:\/\//, '')
      .replace(/\/$/, '')
  }

  function suggestName(value: string) {
    const service = normalize(value)
      .replace(/^api\./, '')
      .split('.')[0]
    if (!service) return ''
    const prefix = service.toUpperCase().replace(/[^A-Z0-9]+/g, '_')
    const reserved = /^(LUMI|SMOLVM|SMOL|LD|DYLD)(_|$)/.test(prefix)
    return (!reserved && /^[A-Z]/.test(prefix) ? prefix : 'APP_' + prefix).slice(0, 58) + '_TOKEN'
  }

  async function save(event: SubmitEvent) {
    event.preventDefault()
    if (busy) return
    if (view === 'delete' && selected) {
      await update('connections/' + selected.id, 'DELETE', 'Connection deleted.')
      return
    }
    if (view === 'add' && connections.some((item) => item.name === name)) {
      error = 'You already have a connection with that name. Choose a different name.'
      return
    }
    // Keep the value in the password field only until submission. Never bind it
    // to project, chat or component state.
    const key = dialog.querySelector<HTMLInputElement>('input[type=password]')
    if (!key) return
    const secret = key.value
    key.value = ''
    if (view === 'replace' && selected) {
      await update('connections/' + selected.id, 'PUT', 'Key replaced.', { secret })
    } else {
      await update(
        'connections',
        'POST',
        project ? 'Connected to ' + host + '.' : 'Connection saved.',
        {
          host,
          name,
          secret,
          projectId: project?.id,
        },
      )
    }
  }

  async function update(
    endpoint: string,
    method: 'POST' | 'PUT' | 'DELETE',
    message: string,
    body?: object,
  ) {
    if (busy) return
    busy = true
    error = notice = ''
    try {
      await writeConnection(endpoint, method, body)
      const resume = suggested && network !== false && !shown[0]?.enabled
      reset()
      notice = resume ? message + ' Ask Lumi to continue.' : message
      await Promise.all([load(), changed?.()])
    } catch (e) {
      report(e)
    } finally {
      busy = false
    }
  }
</script>

<dialog
  bind:this={dialog}
  aria-label="Connections"
  oncancel={(e) => {
    if (busy) e.preventDefault()
  }}
  onclose={reset}
>
  <div class="dialog-title">
    <Plug size={20} />
    {view === 'list'
      ? 'Connections'
      : view === 'add'
        ? 'Add connection'
        : view === 'replace'
          ? 'Replace key'
          : 'Delete connection?'}
    <button aria-label="Close" disabled={busy} onclick={() => dialog.close()}>
      <X size={20} />
    </button>
  </div>
  {#if network === false}
    <p class="warning">Network access is off. Turn it on in App server to use connections.</p>
  {/if}
  {#if local && (view === 'list' || view === 'add')}
    <p class="warning">Anyone in this local workspace can use saved connections.</p>
  {/if}
  {#if loading}
    <p role="status">Loading connections…</p>
  {:else if view === 'list'}
    {#if project}
      <p>
        Choose which services <strong>{project.title}</strong> and its coding agent can use. They can
        make requests with the key’s permissions. Changing access reloads the app.
      </p>
    {:else}
      <p>
        Save a service key once, then open Connections in each app that should use it. Lumi keeps
        the key out of chat and source code.
      </p>
    {/if}
    {#if suggested && !notice && !error}
      <p class="warning">
        Lumi requested <strong>{suggested.host}</strong>. Check the address before connecting.
      </p>
    {/if}
    {#if notice}<p role="status">{notice}</p>{/if}
    {#if shown.length}
      <ul>
        {#each shown as item (item.id)}
          <li>
            <div>
              <strong>{item.host}</strong>
              <small>{item.name}</small>
            </div>
            {#if project}
              <button
                class="secondary"
                disabled={busy}
                onclick={() =>
                  update(
                    path + '/' + item.id,
                    'PUT',
                    item.enabled
                      ? 'Disconnected from ' + item.host + '.'
                      : 'Connected to ' + item.host + '.',
                    { enabled: !item.enabled },
                  )}
              >
                {item.enabled ? 'Disconnect' : 'Connect'}
              </button>
            {:else}
              <button class="secondary" disabled={busy} onclick={() => edit('replace', item)}>
                Replace key
              </button>
              <button
                class="remove"
                aria-label="Delete"
                title="Delete"
                disabled={busy}
                onclick={() => edit('delete', item)}
              >
                <Trash2 size={16} />
              </button>
            {/if}
          </li>
        {/each}
      </ul>
    {/if}
    <button
      class="primary"
      disabled={busy}
      onclick={() => {
        suggested = undefined
        void edit('add')
      }}
    >
      <Plus size={17} /> Add connection
    </button>
  {:else}
    <form class="fields" autocomplete="off" onsubmit={save}>
      {#if view === 'add'}
        {#if suggested}
          <p class="warning">
            Lumi suggested <strong>{suggested.host}</strong>. Check the address before entering a
            key.
          </p>
        {/if}
        <label>
          Service host
          <input
            type="text"
            aria-label="Service host"
            required
            maxlength="253"
            pattern="([a-z0-9\-]+\.)+[a-z0-9\-]+"
            title="Enter the service host without a path or port, like api.github.com."
            spellcheck="false"
            autocapitalize="off"
            placeholder="api.github.com"
            bind:value={host}
            onblur={() => (host = normalize(host))}
            disabled={busy}
          />
          <small>
            Lumi sends the key only to this host over HTTPS. Apps can’t reach private network
            addresses.
          </small>
        </label>
        <label>
          Connection name
          <input
            type="text"
            aria-label="Connection name"
            required
            pattern="[A-Z][A-Z0-9_]*_(TOKEN|KEY|SECRET|PASSWORD)"
            title="Use capital letters, numbers and underscores. End with _TOKEN, _KEY, _SECRET or _PASSWORD."
            maxlength="64"
            spellcheck="false"
            placeholder="GITHUB_TOKEN"
            bind:value={() => name, (value) => (customName = value)}
            disabled={busy}
          />
          <small>Lumi uses this name in your app’s code.</small>
        </label>
      {:else if selected}
        <div><strong>{selected.host}</strong><small>{selected.name}</small></div>
        {#if view === 'delete'}
          <p>
            Every connected app will lose access. To revoke the key itself, visit the service that
            issued it.
          </p>
        {:else}
          <p>Every connected app will use the new key.</p>
        {/if}
      {/if}
      {#if view !== 'delete'}
        <label>
          API key or token
          <input
            type="password"
            autocomplete="new-password"
            required
            maxlength="8192"
            pattern="[!-~]+"
            title="Enter just the key, without spaces."
            disabled={busy}
          />
        </label>
        {#if project}
          <p>
            <strong>{project.title}</strong> and its coding agent can use the key’s permissions. Connecting
            reloads the app.
          </p>
        {/if}
      {/if}
      <div class="actions">
        <button type="button" disabled={busy} onclick={reset}>Cancel</button>
        <button type="submit" class={['primary', { remove: view === 'delete' }]} disabled={busy}>
          {#if busy}Saving…
          {:else if view === 'delete'}<Trash2 size={16} />Delete connection
          {:else}<KeyRound size={16} />{view === 'replace'
              ? 'Save new key'
              : project
                ? 'Save and connect'
                : 'Save connection'}
          {/if}
        </button>
      </div>
    </form>
  {/if}
  {#if error}
    <p role="alert">{error}</p>
    <ErrorReference id={errorId} />
  {/if}
</dialog>

<style>
  dialog {
    width: min(510px, 94vw);
    max-height: 88dvh;
    overflow-wrap: anywhere;
    font-size: 14px;
  }
  .dialog-title {
    justify-content: start;
  }
  .warning {
    padding: 12px;
    border-radius: 12px;
    background: var(--subtle);
    color: var(--ink);
  }
  .warning + p,
  .warning + form,
  p + .warning,
  [role='alert'],
  [role='status'],
  p + button {
    margin-top: 16px;
  }
  [role='status'] {
    color: var(--ink);
    font-weight: 650;
  }
  ul {
    padding: 0;
    margin: 14px 0 20px;
    list-style: none;
  }
  li {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 14px 0;
    border-bottom: 1px solid var(--line);
  }
  li div {
    min-width: 0;
    margin-right: auto;
  }
  small {
    display: block;
    margin-top: 5px;
  }
  .fields small {
    text-align: left;
  }
  .secondary,
  .remove {
    padding: 10px;
    border-radius: 10px;
    flex: none;
  }
  .secondary {
    border: 1px solid var(--line);
    font-size: 13px;
  }
  button:not(.primary):enabled:hover {
    background: var(--hover);
  }
  .remove {
    color: light-dark(#a21a34, #ffa0ac);
  }
  .primary.remove {
    color: white;
    background: #a21a34;
  }
  .primary.remove:enabled:hover {
    background: #82142a;
  }
  button:disabled {
    opacity: 0.6;
  }
  @media (max-width: 480px) {
    dialog {
      padding: 18px;
    }
    .fields {
      gap: 14px;
    }
    .warning {
      padding: 9px;
      font-size: 13px;
    }
    li {
      flex-wrap: wrap;
    }
    li div {
      flex-basis: 100%;
    }
  }
</style>
