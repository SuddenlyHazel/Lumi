<script lang="ts">
  import { untrack } from 'svelte'
  import { ChevronRight } from '@lucide/svelte'
  import ErrorReference from './ErrorReference.svelte'
  import { RequestError, savePortPolicy, type PortPolicy } from './workspace'

  let { policy, reviewed }: { policy: PortPolicy; reviewed: () => Promise<void> } = $props()
  // Network refreshes every five seconds. Keep unsaved edits until the
  // policy revision changes, even if other requests arrive during review.
  let automatic = $state(untrack(() => policy.autoAccept !== null))
  let address = $state(untrack(() => policy.autoAccept ?? '127.0.0.1'))
  let busy = $state(false)
  let error = $state<{ message: string; traceId?: string }>()
  const selection = $derived(automatic ? address.trim() : null)

  async function save(event: SubmitEvent) {
    event.preventDefault()
    if (busy || selection === policy.autoAccept) return
    busy = true
    error = undefined
    try {
      await savePortPolicy({ revision: policy.revision, autoAccept: selection })
      await reviewed()
    } catch (e) {
      error =
        e instanceof RequestError
          ? e
          : { message: 'Couldn’t reach Lumi. Refresh Network to check the policy.' }
    } finally {
      busy = false
    }
  }
</script>

<details>
  <summary>
    <ChevronRight size={16} />
    <strong>Port policy</strong>
    <span>{policy.autoAccept ? 'Auto accept · ' + policy.autoAccept : 'Manual review'}</span>
  </summary>
  <form onsubmit={save}>
    <label>
      New port requests
      <select bind:value={automatic}>
        <option value={false}>Manual review</option>
        <option value={true}>Auto accept</option>
      </select>
    </label>
    {#if automatic}
      <label>Host IPv4 address<input required autocomplete="off" bind:value={address} /></label>
      <p>
        Any published app can open its requested TCP or UDP port here without further review. These
        connections bypass Lumi sign-in. Busy ports stay pending.
      </p>
      <p>Use 127.0.0.1 for this host only. Choose a LAN or VPN address to allow other devices.</p>
    {:else}
      <p>An operator reviews each new request and chooses the host address and port.</p>
    {/if}
    <p>Changing this policy leaves existing requests and approvals in place.</p>
    {#if error}
      <p role="alert">{error.message}</p>
      <ErrorReference id={error.traceId} />
    {/if}
    <button class="primary" disabled={busy || selection === policy.autoAccept}>Save policy</button>
  </form>
</details>

<style>
  details {
    border: 1px solid var(--line);
    border-radius: 14px;
    margin-bottom: 14px;
  }
  summary {
    cursor: pointer;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 14px;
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
  span {
    margin-left: auto;
    text-align: right;
    color: var(--muted);
    font-size: 13px;
  }
  form {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 10px;
    padding: 0 16px 16px;
  }
  form > :global(:not(label)) {
    grid-column: 1 / -1;
  }
  label {
    font-weight: 600;
  }
  input,
  select {
    display: block;
    width: 100%;
    margin-top: 5px;
    background: var(--field);
    padding: 9px;
    border-radius: 8px;
    border: 1px solid var(--border);
    font-weight: 400;
  }
  p {
    margin: 0;
    font-size: 13px;
  }
  button {
    justify-self: end;
    min-height: 36px;
    border-radius: 9px;
  }
  @media (max-width: 480px) {
    form {
      grid-template-columns: minmax(0, 1fr);
    }
    summary {
      flex-wrap: wrap;
    }
    span {
      text-align: left;
    }
  }
</style>
