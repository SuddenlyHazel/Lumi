<script lang="ts">
  import { type Board, bytes, duration } from './operations'
  let { board }: { board: Board } = $props()
  const host = $derived(board.host)
  const config = $derived(board.config)
  const eligible = $derived(board.machines.filter((m) => m.enabled).length)
  const concurrent = $derived(board.limit ? Math.min(eligible, board.limit) : eligible)
  const cpu = $derived(eligible * config.vcpus)
  const memory = $derived(eligible * config.memory)
</script>

<section>
  <h2>Host information</h2>
  <dl>
    <dt>Lumi</dt>
    <dd>{config.version}</dd>
    <dt>Host uptime</dt>
    <dd>{duration(host.uptime)}</dd>
    <dt>Linux kernel</dt>
    <dd>{host.kernel ?? '—'}</dd>
    <dt>Virtualization</dt>
    <dd>{host.kvm}</dd>
    <dt>Agent privileges</dt>
    <dd>{config.agentPrivileges}</dd>
    <dt>Idle timeout</dt>
    <dd>{config.idleSeconds ? duration(config.idleSeconds) : 'Off'}</dd>
    <dt>Running limit</dt>
    <dd>
      {board.limit || 'Unlimited'}{board.maximum !== board.limit
        ? ' of ' + board.maximum + ' configured'
        : ''}
    </dd>
  </dl>
</section>
<section>
  <h2>Guest allocations</h2>
  <p>If all drafts and active publications ran together</p>
  <dl>
    <dt>Machines</dt>
    <dd>{eligible}</dd>
    <dt>CPU</dt>
    <dd>{cpu} vCPUs · {host.cores} host cores</dd>
    <dt>Memory</dt>
    <dd>{bytes(memory)} · {bytes(host.total)} host RAM</dd>
  </dl>
  {#if concurrent < eligible}
    <p>
      The current limit allows up to {concurrent} of these machines at once, assigning {concurrent *
        config.vcpus} vCPUs and {bytes(concurrent * config.memory)}.
    </p>
  {/if}
  <p>
    Each VM gets {config.vcpus} vCPUs and {bytes(config.memory)} of guest memory. Actual usage varies.
    Leave room for the host and temporary VMs.
  </p>
</section>

<style>
  section {
    border: 1px solid var(--line);
    background: var(--panel);
    border-radius: 18px;
    padding: 20px;
    min-width: 0;
  }
  h2 {
    font-size: 19px;
    letter-spacing: -0.03em;
  }
  dl {
    display: grid;
    grid-template-columns: auto minmax(0, 1fr);
    gap: 10px 12px;
    margin: 16px 0 0;
  }
  dt,
  p {
    color: var(--muted);
  }
  dd {
    margin: 0;
    text-align: right;
    font-weight: 600;
  }
  p {
    margin: 12px 0 0;
  }
</style>
