<script lang="ts">
  import { Globe, Moon, Play, Power, RotateCw, Server, X } from '@lucide/svelte'
  import ErrorReference from './ErrorReference.svelte'
  import type { Runtime, RuntimeAction } from './workspace'
  let {
    runtime,
    error,
    errorId,
    busy,
    pending,
    services,
    apply,
  }: {
    runtime?: Runtime
    error: string
    errorId?: string
    busy: boolean
    pending?: RuntimeAction
    services: () => void
    apply: (action: RuntimeAction) => Promise<void>
  } = $props()

  let dialog: HTMLDialogElement
  const names = {
    active: 'Running',
    idle: 'Idle',
    suspended: 'Sleeping',
    stopped: 'Stopped',
    starting: 'Starting…',
    unavailable: 'Unavailable',
  }
  const actions = {
    start: 'Starting…',
    stop: 'Stopping…',
    restart: 'Restarting…',
    suspend: 'Suspending…',
    'always-on': 'Updating…',
    auto: 'Updating…',
    'network-on': 'Restarting…',
    'network-off': 'Restarting…',
  }
  let up = $derived(runtime?.state === 'active' || runtime?.state === 'idle')
  let label = $derived(
    pending
      ? actions[pending]
      : error
        ? 'Check server'
        : runtime
          ? names[runtime.state]
          : 'App server',
  )
  let disabled = $derived(busy || !!pending || runtime?.state === 'starting')
</script>

<button
  class={['badge', { up: up && !error, problem: !!error }]}
  aria-label={'App server · ' + label}
  title={'App server · ' + label}
  onclick={() => dialog.showModal()}
>
  <i></i><span>{label}</span><Server size={17} />
</button>
<dialog bind:this={dialog} aria-labelledby="runtime-title">
  <div class="dialog-title" id="runtime-title">
    <Server size={20} />App server<button aria-label="Close" onclick={() => dialog.close()}>
      <X size={21} />
    </button>
  </div>
  <p role="status">{label}</p>
  <button
    onclick={() => {
      dialog.close()
      services()
    }}
  >
    View services
  </button>
  {#if error}
    <p role="alert">{error}</p>
    <ErrorReference id={errorId} />
  {/if}
  <div class="options">
    {#if up}
      <button {disabled} onclick={() => apply('restart')}><RotateCw size={16} />Restart</button>
      <button {disabled} onclick={() => apply('suspend')}><Moon size={16} />Suspend</button>
    {:else}
      <button {disabled} onclick={() => apply('start')}>
        <Play size={16} />{runtime?.state === 'suspended' ? 'Resume' : 'Start'}
      </button>
    {/if}
    {#if up || runtime?.state === 'suspended'}
      <button {disabled} onclick={() => apply('stop')}><Power size={16} />Stop</button>
    {/if}
  </div>
  <p>Stopping closes running processes. Your project files stay saved.</p>
  {#if runtime}
    <button
      class="setting"
      role="switch"
      aria-checked={runtime.alwaysOn}
      {disabled}
      onclick={() => apply(runtime?.alwaysOn ? 'auto' : 'always-on')}
    >
      <Moon size={16} />Keep running when idle
    </button>
    <p>Enable this if your app needs to run background jobs while you’re away.</p>
    <button
      class="setting"
      role="switch"
      aria-checked={runtime.network}
      {disabled}
      onclick={() => apply(runtime?.network ? 'network-off' : 'network-on')}
    >
      <Globe size={16} />Network access
    </button>
    <p>
      Allow internet access. Your apps can still reach each other over Lumi’s private network when
      this is off. Changing this setting restarts the server.
    </p>
  {/if}
</dialog>

<style>
  .badge {
    min-height: 32px;
    padding: 6px 12px;
    border: 1px solid var(--line);
    background: var(--panel);
    border-radius: 32px;
    color: var(--muted);
    gap: 7px;
    font-size: 13px;
    white-space: nowrap;
  }
  .badge i {
    width: 8px;
    height: 8px;
    background: #958592;
    border-radius: 50%;
  }
  .badge.up i {
    background: light-dark(#519273, #80d6a8);
  }
  .badge.problem i {
    background: light-dark(#c54f36, #ff9582);
  }
  .badge :global(svg) {
    display: none;
  }
  .options {
    display: flex;
    gap: 6px;
    flex-wrap: wrap;
    margin: 16px 0 8px;
  }
  .options button {
    padding: 8px 10px;
    border: 1px solid var(--line);
    border-radius: 10px;
    min-height: 38px;
    font-size: 14px;
  }
  .options button:enabled:hover,
  .badge:hover {
    background: var(--hover);
  }
  button:disabled {
    opacity: 0.55;
  }
  .setting {
    display: flex;
    width: 100%;
    margin: 18px 0 7px;
    padding-top: 18px;
    border-top: 1px solid var(--line);
    font-size: 15px;
    text-align: left;
  }
  .setting::after {
    content: '';
    margin-left: auto;
    width: 36px;
    height: 21px;
    border-radius: 20px;
    flex: none;
    background:
      radial-gradient(circle at 11px center, white 7px, transparent 8px),
      light-dark(#928894, #73647b);
  }
  .setting[aria-checked='true']::after {
    background:
      radial-gradient(circle at 25px center, white 7px, transparent 8px),
      light-dark(#4d3155, #b95181);
  }
  p {
    font-size: 14px;
  }
  [role='status'] {
    font-weight: 650;
    color: var(--ink);
  }
  @media (max-width: 720px) {
    .badge span {
      display: none;
    }
    .badge :global(svg) {
      display: block;
    }
    .badge {
      padding: 8px 6px;
      min-height: 38px;
      border: none;
      background: none;
      gap: 3px;
    }
    .badge i {
      width: 6px;
      height: 6px;
    }
  }
</style>
