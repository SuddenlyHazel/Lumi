<script lang="ts">
  import { onMount } from 'svelte'
  import { ArrowUpRight, PanelsTopLeft } from '@lucide/svelte'
  import { publishedLink, request, type PublishedApp } from './workspace'

  type Listing = PublishedApp & { mine: boolean }
  let apps = $state<Listing[]>()
  let failed = $state(false)
  let loading = false

  async function load() {
    if (loading) return
    failed = false
    loading = true
    try {
      apps = await request<Listing[]>('published')
    } catch {
      failed = true
    } finally {
      loading = false
    }
  }

  onMount(() => void load())
</script>

<svelte:window onfocus={load} />
<section aria-labelledby="published-title">
  <h2 id="published-title">Published apps</h2>
  {#if failed}
    <p role="alert">Couldn’t load published apps. <button onclick={load}>Try again</button></p>
  {:else if !apps}
    <p role="status">Loading apps…</p>
  {:else if apps.length}
    <div class="list">
      {#each apps as app (app.id)}
        <a
          href={publishedLink(app.id)}
          target="_blank"
          rel="noopener"
          referrerpolicy="origin"
          aria-label={app.title}
          title={app.title + ' · Open in a new tab'}
        >
          <span class="icon"><PanelsTopLeft size={20} /></span>
          <span class="details">
            <strong>{app.title}</strong>
            <small>{app.mine ? 'Published by you · ' : ''}Version {app.version}</small>
          </span>
          <ArrowUpRight size={18} />
        </a>
      {/each}
    </div>
  {:else}
    <p>
      Apps shared with everyone in Lumi will appear here. To share yours, open a draft and choose <strong>
        Publish
      </strong>.
    </p>
  {/if}
</section>

<style>
  section {
    margin-bottom: 44px;
  }
  p {
    margin-top: 10px;
    font-size: 15px;
  }
  .list {
    margin-top: 16px;
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(280px, 100%), 1fr));
    gap: 12px;
  }
  a {
    display: flex;
    align-items: center;
    gap: 13px;
    padding: 14px 16px;
    text-decoration: none;
    color: inherit;
    background: var(--panel);
    border: 1px solid var(--line);
    border-radius: 16px;
    box-shadow: 0 3px 5px var(--shadow);
  }
  a:hover {
    border-color: var(--focus-border);
    box-shadow: 0 4px 12px var(--shadow);
  }
  .icon {
    background: light-dark(#f6e9ee, #4c3048);
    color: var(--accent);
    border-radius: 12px;
    padding: 10px;
    display: flex;
  }
  .details {
    flex: 1;
    min-width: 0;
    display: grid;
    gap: 3px;
  }
  .details strong {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
</style>
