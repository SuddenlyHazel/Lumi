<script lang="ts">
  import type { Point } from './operations'
  let {
    title,
    value,
    note,
    points,
    index,
    step,
    format,
  }: {
    title: string
    value: string
    note: string
    points: Point[]
    index: 1 | 2 | 3
    step: number
    format: (n: number) => string
  } = $props()
  const series = $derived(points.filter((p) => p[index] != null))
  const max = $derived(Math.max(index === 1 ? 100 : 1, ...series.map((p) => p[index]!)))
  const end = $derived(points.at(-1)?.[0] ?? 0)
  const duration = $derived(step === 5 ? 3600 : step === 60 ? 86400 : 2592000)
  const x = (p: Point) => 300 * (1 - (end - p[0]) / duration)
  const y = (p: Point) => 51 - (46 * p[index]!) / max
  const line = $derived(
    series
      .map((p, i) => (i && p[0] - series[i - 1][0] <= step * 1.5 ? 'L' : 'M') + x(p) + ' ' + y(p))
      .join(' '),
  )
  let cursor = $state<number>()
  const selected = $derived(
    cursor == null ? undefined : series.find((p) => Math.abs(x(p) - cursor!) < 3),
  )
</script>

<section>
  <h2>{title}</h2>
  <strong>{value}</strong>
  <p>{note}</p>
  <svg
    viewBox="0 0 300 56"
    preserveAspectRatio="none"
    role="img"
    aria-label={title + ' history'}
    onpointermove={(e) => (cursor = (300 * e.offsetX) / e.currentTarget.clientWidth)}
    onpointerleave={() => (cursor = undefined)}
  >
    <path d="M0 5H300M0 28H300M0 51H300" stroke="var(--line)" stroke-dasharray="3 4" />
    <path
      d={line}
      stroke="currentColor"
      stroke-width="2"
      vector-effect="non-scaling-stroke"
      fill="none"
      stroke-linejoin="round"
    />
    {#if series.length}
      {const p = $derived(selected ?? series[series.length - 1])}
      <circle cx={x(p)} cy={y(p)} r="3.5" fill="currentColor" />
    {/if}
  </svg>
  <small>
    {#if selected}{new Date(selected[0] * 1000).toLocaleString()} · {format(
        selected[index]!,
      )}{:else if series.length}Peak {format(
        Math.max(...series.map((p) => p[index]!)),
      )}{:else}Waiting for readings…{/if}
  </small>
</section>

<style>
  section {
    padding: 20px;
    background: var(--panel);
    border: 1px solid var(--line);
    border-radius: 18px;
    min-width: 0;
  }
  h2 {
    font-size: 15px;
    letter-spacing: -0.01em;
    color: var(--muted);
  }
  strong {
    display: block;
    margin: 5px 0 0;
    font-size: clamp(23px, 2.5vw, 34px);
    letter-spacing: -0.05em;
    font-weight: 600;
  }
  p,
  small {
    font-size: 13px;
    color: var(--muted);
  }
  svg {
    margin: 14px 0 4px;
    display: block;
    width: 100%;
    height: 56px;
    color: var(--accent);
  }
</style>
