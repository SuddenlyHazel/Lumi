<script lang="ts">
  import { untrack } from 'svelte'
  import ErrorReference from './ErrorReference.svelte'
  import { RequestError, reviewPort, type PortDecision, type PortRecord } from './workspace'

  let {
    item,
    operator,
    reviewed,
  }: {
    item: PortRecord
    operator: boolean
    reviewed: () => Promise<void>
  } = $props()

  const labels = { pending: 'Pending', approved: 'Approved', denied: 'Denied', revoked: 'Revoked' }
  let ip = $state('127.0.0.1')
  let port = $state(untrack(() => item.port))
  let busy = $state(false)
  let error = $state<{ message: string; traceId?: string }>()
  const stale = $derived(!item.draft && !item.published)

  async function decide(decision: PortDecision) {
    if (busy) return
    busy = true
    error = undefined
    try {
      await reviewPort(item.id, decision)
      await reviewed()
    } catch (e) {
      error =
        e instanceof RequestError
          ? e
          : { message: 'Couldn’t reach Lumi. Refresh Network to check the request.' }
    } finally {
      busy = false
    }
  }

  function approve(event: SubmitEvent) {
    event.preventDefault()
    if (item.status !== 'approved') {
      void decide({
        action: 'approve',
        expected: item.status,
        listen: ip.trim() + ':' + port,
      })
    }
  }
</script>

<article>
  <div class="heading">
    <strong>{item.title} · {item.service}</strong>
    <span class={{ live: item.listening }}>
      {item.reserved ? 'Blocked' : item.listening ? 'Listening' : labels[item.status]}
    </span>
  </div>
  <small>
    {item.protocol.toUpperCase()} · App port {item.port}{item.automatic === 'accepted'
      ? ' · Auto accepted'
      : ''}
  </small>
  <p>{item.reason}</p>
  {#if operator}
    <details>
      <summary>Project and owner</summary>
      <small>Project <code>{item.project}</code></small>
      <small>Owner <code>{item.owner}</code></small>
    </details>
  {/if}
  {#if item.automatic === 'queued'}
    <p>Checking port availability…</p>
  {:else if item.automatic === 'blocked' && !stale}
    <p>Auto accept couldn’t assign this port. An operator can choose another address or port.</p>
  {/if}
  {#if stale && !item.reserved}
    <p>
      This service has changed or was removed. The port stays closed unless a matching version is
      published.
    </p>
  {/if}
  {#if item.status === 'approved'}
    <p>
      <code>{item.listen}</code>
      {#if item.reserved}
        · Lumi now uses this TCP port. The app cannot receive connections here.
        {#if operator && !stale}
          Revoke this approval, then approve a different host port.
        {/if}
      {:else if !item.listening && !stale}
        {item.published
          ? ' · Closed. Check the host address and port availability.'
          : ' · Opens on publication.'}
      {/if}
    </p>
    {#if operator}
      <button class="secondary" disabled={busy} onclick={() => decide({ action: 'revoke' })}>
        Revoke
      </button>
    {/if}
  {:else if operator}
    {#if !stale || item.status === 'pending'}
      <details>
        <summary>Review port</summary>
        <form onsubmit={approve}>
          {#if !stale}
            <label>Host IPv4 address<input required bind:value={ip} autocomplete="off" /></label>
            <label>
              Host port<input type="number" min="1024" max="65535" required bind:value={port} />
            </label>
            <small>
              Use 127.0.0.1 for access from this host only. Choose a LAN address to allow other
              devices.
              {item.published
                ? 'Approval opens the port immediately.'
                : 'The port opens when this version is published.'}
            </small>
          {/if}
          <div class="actions">
            {#if item.status === 'pending'}
              <button
                type="button"
                class="secondary"
                disabled={busy}
                onclick={() => decide({ action: 'deny' })}
              >
                Deny
              </button>
            {/if}
            {#if !stale}
              <button class="primary" disabled={busy}>Approve</button>
            {/if}
          </div>
        </form>
      </details>
    {/if}
  {/if}
  {#if error}
    <p role="alert">{error.message}</p>
    <ErrorReference id={error.traceId} />
  {/if}
</article>

<style>
  article {
    background: var(--subtle);
    border-radius: 14px;
    margin: 12px 0;
    padding: 14px 16px;
  }
  .heading {
    display: flex;
    gap: 8px;
    justify-content: space-between;
  }
  span {
    font-weight: 600;
    flex-shrink: 0;
  }
  .live {
    color: light-dark(#237252, #80d6a8);
  }
  small {
    display: block;
    font-size: 13px;
    color: var(--muted);
  }
  p {
    margin: 6px 0;
  }
  summary {
    cursor: pointer;
    padding: 6px 0;
    font-weight: 600;
  }
  code {
    user-select: all;
  }
  button {
    min-height: 36px;
    border-radius: 9px;
    margin-top: 6px;
  }
  .secondary {
    padding: 0 14px;
    background: var(--panel);
    border: 1px solid var(--line);
  }
  form {
    display: grid;
    gap: 8px;
    grid-template-columns: minmax(0, 2fr) minmax(90px, 1fr);
  }
  form small,
  .actions {
    grid-column: 1/-1;
  }
  .actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
  }
  input {
    width: 100%;
    margin-top: 4px;
    padding: 8px;
    background: var(--field);
    border: 1px solid var(--border);
    border-radius: 8px;
  }
  @media (max-width: 420px) {
    form {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
