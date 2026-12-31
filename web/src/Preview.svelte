<script lang="ts">
  import { use, init } from 'echarts/core'
  import { BarChart, LineChart } from 'echarts/charts'
  import { GridComponent, TooltipComponent } from 'echarts/components'
  import { CanvasRenderer } from 'echarts/renderers'
  import '@fontsource/ibm-plex-sans/400.css'
  import '@carbon/web-components/es/components/button/index.js'
  import type { Example } from './workspace'
  use([BarChart, LineChart, GridComponent, TooltipComponent, CanvasRenderer])
  let { type, dark }: { type: Example; dark: boolean } = $props()
  const samples = {
    energy: {
      unit: 'kWh',
      labels: ['00', '03', '06', '09', '12', '15', '18', '21'],
      data: [2.1, 1.2, 2.3, 4.1, 3.2, 4.8, 7, 4.7],
      caption: 'Hourly readings',
      color: '#855cc8',
      darkColor: '#bf9cf3',
    },
    spending: {
      unit: 'USD',
      labels: ['Rent', 'Food', 'Travel', 'Bills', 'Other'],
      data: [1120, 410, 230, 160, 138],
      caption: 'Monthly spending',
      color: '#d37550',
      darkColor: '#ffa885',
    },
    focus: {
      unit: 'hours',
      labels: ['Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Sun'],
      data: [3, 5, 4, 6, 4, 1, 2],
      caption: 'Focused time',
      color: '#438f7f',
      darkColor: '#7bd4bb',
    },
  }
  let container: HTMLDivElement
  let alt = $state(false)
  const sample = $derived(samples[type])
  const values = $derived(sample.data.map((n) => (alt ? Math.round(n * 8) / 10 : n)))
  $effect(() => {
    const chart = init(container, dark ? 'dark' : 'default')
    const line = type === 'energy'
    chart.setOption({
      backgroundColor: 'transparent',
      color: [dark ? sample.darkColor : sample.color],
      grid: { top: 22, left: 48, right: 22, bottom: 40 },
      tooltip: { trigger: 'axis', renderMode: 'richText' },
      xAxis: { type: 'category', data: sample.labels, axisTick: { show: false } },
      yAxis: { type: 'value', splitLine: { lineStyle: { color: dark ? '#493c50' : '#eee9f0' } } },
      series: [
        {
          name: sample.unit,
          type: line ? 'line' : 'bar',
          data: values,
          areaStyle: line ? { opacity: 0.15 } : undefined,
          barMaxWidth: 48,
          itemStyle: { borderRadius: [6, 6, 0, 0] },
          smooth: true,
        },
      ],
    })
    const observer = new ResizeObserver(() => chart.resize())
    observer.observe(container)
    return () => {
      observer.disconnect()
      chart.dispose()
    }
  })
</script>

<div class="sample">
  <p>{sample.caption} · {sample.unit}</p>
  <div
    class="plot"
    role="img"
    aria-label={sample.labels.map((l, i) => l + ': ' + values[i] + ' ' + sample.unit).join(', ')}
    bind:this={container}
  ></div>
  <!-- Carbon renders a native, keyboard-accessible button inside its shadow root. -->
  <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
  <cds-button size="sm" kind="tertiary" onclick={() => (alt = !alt)}>
    {alt ? 'Show original sample' : 'Try another sample'}
  </cds-button>
</div>

<style>
  .sample {
    font-family: 'IBM Plex Sans', sans-serif;
    --cds-button-tertiary: light-dark(#0f62fe, #a6c8ff);
    --cds-button-tertiary-hover: light-dark(#0050e6, #d0e2ff);
    --cds-button-tertiary-active: light-dark(#002d9c, #78a9ff);
    --cds-text-inverse: light-dark(white, #161616);
    --cds-focus: var(--cds-button-tertiary);
    --cds-background: var(--panel);
  }
  .plot {
    width: 100%;
    height: 255px;
  }
</style>
