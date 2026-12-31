<script lang="ts">
  import { ChartNoAxesColumn, X } from '@lucide/svelte'
  import { request } from './workspace'

  type Totals = {
    requests: number
    inputTokens: number
    cachedInputTokens: number
    cacheWriteTokens: number
    outputTokens: number
    reasoningTokens: number
    totalTokens: number
    estimatedUsd: number | null
    unpricedRequests: number
    missingUsageRequests: number
  }
  type Period = 'month' | 'allTime'
  type Usage = Record<Period, Totals> & {
    monthStart: string
    projects: (Record<Period, Totals> & { id: string; title: string })[]
  }

  const count = new Intl.NumberFormat()
  const usd = new Intl.NumberFormat('en-US', { style: 'currency', currency: 'USD' })
  const date = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeZone: 'UTC' })
  let dialog: HTMLDialogElement
  let period = $state<Period>('month')
  let data = $state<Promise<Usage>>()

  function partial(totals: Totals) {
    return (
      totals.estimatedUsd != null &&
      (totals.unpricedRequests > 0 || totals.missingUsageRequests > 0)
    )
  }

  function cost(amount: number | null) {
    if (amount == null) return 'Unavailable'
    return amount > 0 && amount < 0.01 ? '<$0.01' : usd.format(amount)
  }

  function load() {
    data = request<Usage>('usage')
  }

  export function open() {
    period = 'month'
    load()
    dialog.showModal()
    dialog.scrollTop = 0
  }
</script>

<dialog bind:this={dialog} aria-label="Your AI usage" onclose={() => (data = undefined)}>
  <div class="dialog-title">
    <ChartNoAxesColumn size={20} />Your AI usage
    <button aria-label="Close" onclick={() => dialog.close()}><X size={21} /></button>
  </div>
  {#if data}
    {#await data}
      <p role="status">Loading usage…</p>
    {:then usage}
      {const totals = $derived(usage[period])}
      {const noTokens = $derived(totals.missingUsageRequests === totals.requests)}
      {const projects = $derived(
        usage.projects
          .filter((project) => project[period].requests > 0)
          .sort((a, b) => b[period].totalTokens - a[period].totalTokens),
      )}
      <div class="range">
        <div role="group" aria-label="Time period">
          <button aria-pressed={period === 'month'} onclick={() => (period = 'month')}>
            This month
          </button>
          <button aria-pressed={period === 'allTime'} onclick={() => (period = 'allTime')}>
            All time
          </button>
        </div>
        <small>
          {period === 'month'
            ? 'Since ' + date.format(new Date(usage.monthStart)) + ' (UTC)'
            : 'Since Lumi started tracking usage'}
        </small>
      </div>
      {#if totals.requests === 0}
        <div class="empty" role="status">
          <h2>{period === 'month' ? 'No usage this month' : 'No usage yet'}</h2>
          <p>When you chat with Lumi, your AI usage will appear here.</p>
        </div>
      {:else}
        <dl aria-live="polite">
          <div>
            <dt>{partial(totals) ? 'Partial estimate' : 'Estimated cost'} (USD)</dt>
            <dd class={{ unknown: totals.estimatedUsd == null }}>{cost(totals.estimatedUsd)}</dd>
          </div>
          <div>
            <dt>Model requests</dt>
            <dd>{count.format(totals.requests)}</dd>
          </div>
          <div>
            <dt>{totals.missingUsageRequests ? 'Reported tokens' : 'Total tokens'}</dt>
            <dd class={{ unknown: noTokens }}>
              {noTokens ? 'Unavailable' : count.format(totals.totalTokens)}
            </dd>
          </div>
        </dl>
        <p>
          {#if totals.missingUsageRequests}
            OpenAI sent no token counts for {count.format(totals.missingUsageRequests)}
            {totals.missingUsageRequests === 1 ? 'request' : 'requests'}.
          {/if}
          {#if totals.unpricedRequests}
            Pricing is missing for {count.format(totals.unpricedRequests)}
            {totals.unpricedRequests === 1 ? 'request' : 'requests'}.
          {/if}
          {#if partial(totals)}
            The estimate covers the remaining requests.
          {:else if totals.estimatedUsd != null}
            Lumi estimates costs using the prices set on this server. Your OpenAI bill may differ.
          {/if}
        </p>
        <details>
          <summary>How usage is counted</summary>
          <p>
            One chat message can lead to several requests to the model. Tokens measure how much the
            model reads and generates.
          </p>
          {#if !noTokens}
            <p>
              <strong>Input</strong> · {count.format(totals.inputTokens)} tokens, including
              {count.format(totals.cachedInputTokens)} reused from the cache and
              {count.format(totals.cacheWriteTokens)} written to it.
            </p>
            <p>
              <strong>Output</strong> · {count.format(totals.outputTokens)} tokens, including
              {count.format(totals.reasoningTokens)} used for reasoning.
            </p>
          {/if}
        </details>
        {#if projects.length}
          <h2>By project</h2>
          <ul>
            {#each projects as project (project.id)}
              {const item = $derived(project[period])}
              <li>
                <div>
                  <strong>{project.title}</strong>
                  <small>
                    {count.format(item.requests)}
                    {item.requests === 1 ? 'request' : 'requests'}
                    {#if item.missingUsageRequests !== item.requests}
                      · {count.format(item.totalTokens)}
                      {item.missingUsageRequests ? 'reported tokens' : 'tokens'}
                    {/if}
                  </small>
                </div>
                <span class={{ unknown: item.estimatedUsd == null }}>
                  {cost(item.estimatedUsd)}
                  {#if partial(item)}<small>Partial estimate</small>{/if}
                </span>
              </li>
            {/each}
          </ul>
        {/if}
      {/if}
    {:catch}
      <p role="alert">Lumi couldn’t load your usage. <button onclick={load}>Try again</button></p>
    {/await}
  {/if}
</dialog>

<style>
  dialog {
    width: min(620px, 94vw);
    max-height: min(84dvh, 780px);
    overflow-wrap: anywhere;
    font-size: 14px;
    font-variant-numeric: tabular-nums;
  }
  .dialog-title {
    justify-content: flex-start;
  }
  .range,
  li {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
  }
  .range {
    flex-wrap: wrap;
    margin-bottom: 16px;
  }
  [role='group'] {
    display: flex;
    border-radius: 12px;
    padding: 3px;
    background: var(--subtle);
  }
  [aria-pressed] {
    border-radius: 10px;
    min-height: 36px;
    padding: 0 14px;
    transition: transform 0.18s;
  }
  [aria-pressed='true'] {
    color: var(--on-ink);
    background: var(--ink);
  }
  [aria-pressed='false']:hover,
  summary:hover {
    color: var(--accent);
  }
  dl,
  .empty {
    background: light-dark(#fff7f4, #3a2936);
    border: 1px solid light-dark(#f3dfdc, #5a404f);
    border-radius: 15px;
    padding: 18px;
    margin: 0 0 12px;
  }
  dl {
    grid-template-columns: 1.25fr 1fr 1fr;
  }
  dt {
    color: light-dark(#705569, #e7c5d8);
    font-size: 13px;
  }
  dd {
    text-align: left;
    margin-top: 5px;
    font-size: 22px;
    font-weight: 650;
    letter-spacing: -0.03em;
  }
  .unknown {
    color: var(--muted);
    white-space: nowrap;
    font-weight: 500;
    font-size: 14px;
    letter-spacing: normal;
  }
  dd.unknown {
    line-height: 28px;
  }
  details {
    margin: 12px 0 22px;
  }
  summary {
    width: fit-content;
    cursor: pointer;
    font-weight: 600;
  }
  details p,
  .empty p {
    margin-top: 8px;
  }
  h2 {
    font-size: 17px;
    letter-spacing: -0.02em;
  }
  ul {
    list-style: none;
    padding: 0;
    margin: 6px 0 -10px;
  }
  li {
    padding: 12px 0;
  }
  li + li {
    border-top: 1px solid var(--line);
  }
  li small {
    display: block;
    margin-top: 3px;
  }
  li span {
    flex-shrink: 0;
    text-align: right;
    font-weight: 650;
  }
  @media (max-width: 580px) {
    dialog {
      padding: 18px;
    }
    dl {
      grid-template-columns: 1fr;
      gap: 8px;
      padding: 14px;
    }
    dl div {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 8px;
    }
    dd {
      margin: 0;
      text-align: right;
      font-size: 17px;
    }
    dd.unknown {
      line-height: inherit;
    }
  }
</style>
