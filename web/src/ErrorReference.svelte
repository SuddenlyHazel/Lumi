<script lang="ts">
  import { Check, Copy } from '@lucide/svelte'

  let { id }: { id?: string } = $props()
  let copied = $state<string>()
  let manual = $state<string>()

  async function copy() {
    const value = id
    if (!value) return
    try {
      await navigator.clipboard.writeText(value)
      copied = value
    } catch {
      manual = value
    }
  }
</script>

{#if id}
  <div aria-live="polite">
    {#if manual === id}
      Error ID <code>{id}</code>
    {:else}
      <button type="button" onclick={copy}>
        {#if copied === id}
          <Check size={14} /> Error ID copied
        {:else}
          <Copy size={14} /> Copy error ID
        {/if}
      </button>
    {/if}
  </div>
{/if}

<style>
  div {
    font-size: 13px;
    color: var(--muted);
    margin-top: 4px;
  }
  button {
    min-height: 32px;
    gap: 5px;
  }
  button:hover {
    color: var(--accent);
  }
  code {
    user-select: all;
    overflow-wrap: anywhere;
  }
</style>
