<script lang="ts">
  import type { Example } from './workspace'
  let { type }: { type: Example } = $props()
</script>

<svg viewBox="0 0 210 120" fill="none" class="art" aria-hidden="true">
  <ellipse cx="107" cy="105" rx="67" ry="6" fill="#512b52" opacity=".10" />
  <g stroke="#402938" stroke-width="2.3" stroke-linejoin="round" stroke-linecap="round">
    {#if type === 'energy'}
      <circle cx="135" cy="42" r="23" fill="#ffd264" />
      <path d="M166 43l9 1m-14-17 8-5m-20-7 5-8" />
      <path d="M51 101V58L96 25l45 33v43Z" fill="#fffae8" />
      <path d="M141 101V57l14 9v35Z" fill="#fdba84" />
      <path d="M40 60 88 20Q96 14 104 20L156 61l-10 9-50-38-49 38z" fill="#bd99fd" />
      <path d="M69 101V77q0-18 15-18t15 18v24Z" fill="#ffaba3" />
      <path d="M91 81v3M112 64h17v19h-17zM120 65v18m-8-9h17" />
      <path d="M124 98q-4-9 7-13 9-20 21-4 20-2 16 14-2 8-14 8h-22z" fill="#89c4a0" />
    {:else if type === 'spending'}
      <g transform="rotate(-8 106 69)">
        <path d="M53 50q0-10 13-12l70-7q9 0 10 9v32H53Z" fill="#e38976" />
        <path d="m65 54 28-37 58 46-21 22Z" fill="#a6d5a1" />
        <path d="m76 53 45-33 33 45-55 22Z" fill="#d5efb0" />
        <path d="m91 50 28-21 19 27" stroke="#5e9469" />
        <path d="M52 47q4 6 15 6h78q8 0 8 9v32q0 10-10 10H65q-13 0-13-11Z" fill="#ffac9d" />
        <path d="M156 69h-24q-11 0-11 10t11 10h24z" fill="#fff0d7" />
        <circle cx="132" cy="79" r="3" fill="#72506b" />
      </g>
      <g transform="rotate(16 146 38)">
        <circle cx="146" cy="38" r="23" fill="#ffc455" />
        <circle cx="146" cy="38" r="17" fill="#ffe188" stroke-width="1.6" />
        <path d="M151 32q-3-4-9-1-6 5 4 7 9 1 5 6-5 4-11 0m6-17v21" />
      </g>
    {:else}
      <path d="M80 87 69 105h13l8-13m42-5 10 18h-13l-7-13" fill="#9775bb" />
      <path d="M83 39 66 23M128 38l18-15M98 18h15v13H98Z" fill="#fff6e0" />
      <path d="M48 47q-8-19 9-29 18-10 29 6ZM126 24q14-17 30-6 17 11 7 29Z" fill="#ff9fa1" />
      <circle cx="106" cy="62" r="40" fill="#c29eee" />
      <circle cx="106" cy="62" r="32" fill="#fffcf0" />
      <path d="M106 39v23l15 9" stroke-width="3.5" />
      <circle cx="106" cy="62" r="3" fill="#ef986c" />
      <path d="M81 62h3m44 0h3m-25 22v3M46 25l-6-4m126-3 4-5m-11 0 1-7m-107 8-3-7" />
    {/if}
    <path d="M23 71q8-1 9-10 1 9 9 10-8 2-9 11-1-9-9-11Z" fill="#fffdf1" stroke-width="1.6" />
    <path d="M172 65h10m-5-5v10" stroke-width="2" />
  </g>
</svg>
