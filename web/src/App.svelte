<script lang="ts">
  import { onMount } from 'svelte'
  import { MediaQuery } from 'svelte/reactivity'
  import {
    Activity,
    ArrowLeft,
    ArrowRight,
    ArrowUpRight,
    ChevronDown,
    ChartNoAxesColumn,
    LogOut,
    FileText,
    FolderOpen,
    History,
    Monitor,
    Moon,
    Plug,
    Network,
    Sun,
    SunMoon,
    X,
  } from '@lucide/svelte'
  import Operations from './Operations.svelte'
  import ServicesDialog from './ServicesDialog.svelte'
  import Builder from './Builder.svelte'
  import PublishedApps from './PublishedApps.svelte'
  import ConnectionsDialog from './ConnectionsDialog.svelte'
  import UsageDialog from './UsageDialog.svelte'
  import VersionsDialog from './VersionsDialog.svelte'
  import NetworkDialog from './NetworkDialog.svelte'
  import BriefFields from './BriefFields.svelte'
  import Mascot from './Mascot.svelte'
  import Illustration from './Illustration.svelte'
  import {
    request,
    templates,
    type Host,
    type Project,
    type Example,
    type Brief,
  } from './workspace'

  const systemDark = new MediaQuery('(prefers-color-scheme: dark)')
  let appearance = $state(document.documentElement.dataset.theme || 'system')
  const dark = $derived(appearance === 'dark' || (appearance === 'system' && systemDark.current))
  $effect(() => {
    document.documentElement.dataset.theme = dark ? 'dark' : 'light'
  })

  function chooseAppearance(value: string) {
    appearance = value
    try {
      if (value === 'system') localStorage.removeItem('lumi-appearance')
      else localStorage.setItem('lumi-appearance', value)
    } catch {
      // The choice still works in this tab if storage is unavailable.
    }
  }

  function syncAppearance({ key, newValue }: StorageEvent) {
    if (key === 'lumi-appearance' || key === null)
      appearance = newValue === 'light' || newValue === 'dark' ? newValue : 'system'
  }

  const choices = Object.keys(templates) as Example[]
  const preview = () => import('./Preview.svelte')
  let examples: ReturnType<typeof preview> | undefined = $state()
  let projects = $state<Project[]>([])
  let operations = $state(false)
  let host = $state<Host>()
  type Session = {
    enabled: boolean
    user: { id: string; name: string; username?: string | null } | null
  }
  let session = $state<Session>()
  let usage: UsageDialog
  let services: ServicesDialog
  let catalog = $state(0)
  let versions = $state<VersionsDialog>()
  let network = $state<NetworkDialog>()
  let connections = $state<ConnectionsDialog>()
  let account = $derived(session?.enabled ? session.user : null)
  const failed = new URLSearchParams(location.search).get('signin') === 'failed'
  let signoutFailed = $state(false)

  async function signOut() {
    signoutFailed = false
    try {
      const response = await fetch('/auth/logout', { method: 'POST' })
      if (!response.ok) throw Error()
      new BroadcastChannel('lumi-session').postMessage('logout')
      location.replace('/')
    } catch {
      signoutFailed = true
    }
  }
  let idea = $state('')
  let starter = $state<Brief['starter']>('blank')
  let draft = $state<Brief | Project>()
  let original = $state('')
  let before = $state('')
  let error = $state('')
  let busy = $state(false)
  let building = $state(false)
  let firstPrompt = $state('')
  let modal = $state<HTMLDialogElement>()
  let dirty = $derived(draft && JSON.stringify(draft) !== before)
  onMount(() => {
    const channel = new BroadcastChannel('lumi-session')
    channel.onmessage = () => location.replace('/')
    void load()
    return () => channel.close()
  })

  async function load() {
    error = ''
    try {
      session = await request<Session>('session')
      if (session.enabled && !session.user) return
      ;[projects, host] = await Promise.all([
        request<Project[]>('projects'),
        request<Host>('status'),
      ])
    } catch (e) {
      error = (e as Error).message
    }
  }
  function openDraft(item: Brief | Project, build = false, prompt = '') {
    building = build
    firstPrompt = prompt
    draft = { ...item }
    original = JSON.stringify(draft)
    before = 'id' in item ? original : ''
    error = ''
    if (item.starter !== 'blank') examples ??= preview()
    window.scrollTo(0, 0)
  }
  function home() {
    if (
      busy ||
      (draft &&
        JSON.stringify(draft) !== original &&
        !confirm('Leave without saving these changes?'))
    )
      return
    building = false
    draft = undefined
    error = ''
    window.scrollTo(0, 0)
    void load()
  }
  async function save(input: Project | Brief, build = false) {
    if (busy) return
    busy = true
    error = ''
    try {
      const saved = await request<Project>('projects', input)
      projects = [saved, ...projects.filter((p) => p.id !== saved.id)]
      idea = ''
      starter = 'blank'
      openDraft(saved, build, build ? input.description || input.title : '')
    } catch (e) {
      error = (e as Error).message
    } finally {
      busy = false
    }
  }
  function create(event: SubmitEvent) {
    event.preventDefault()
    if (!idea.trim()) return
    void save(
      {
        title: Array.from(idea.trim().split('\n')[0]).slice(0, 70).join(''),
        description: idea.trim(),
        starter,
      },
      host?.agent.ready,
    )
  }
</script>

<svelte:head>
  <title>{draft?.title || 'My workspace'} · Lumi</title>
  <meta name="theme-color" content={dark ? '#1c1721' : '#fffaf4'} />
</svelte:head>
<svelte:window onstorage={syncAppearance} />

{#snippet appearancePicker()}
  <label class="appearance" title="Appearance">
    {#if appearance === 'system'}
      <SunMoon size={18} />
    {:else if dark}
      <Moon size={18} />
    {:else}
      <Sun size={18} />
    {/if}
    <ChevronDown size={13} />
    <select
      aria-label="Appearance"
      value={appearance}
      onchange={(event) => chooseAppearance(event.currentTarget.value)}
    >
      <option value="system">System</option>
      <option value="light">Light</option>
      <option value="dark">Dark</option>
    </select>
  </label>
{/snippet}

<UsageDialog bind:this={usage} />
<ServicesDialog bind:this={services} signedIn={!!account} unpublished={() => catalog++} />
<NetworkDialog bind:this={network} local={!account} />
{#if !session || (session.enabled && !session.user)}
  <main class="signin">
    {@render appearancePicker()}
    <div class="panel">
      <div class="brand"><img src="/lumi.svg" alt="" />lumi</div>
      {#if error}
        <p role="alert">{error}</p>
        <button class="primary" onclick={load}>Try again</button>
      {:else if session}
        <h1>Welcome to Lumi</h1>
        <p>Sign in to build your own apps and use apps others have published.</p>
        {#if failed}<p role="alert">Sign-in failed or expired. Please try again.</p>{/if}
        <a class="primary" href="/auth/login">Sign in<ArrowRight size={18} /></a>
      {:else}
        <p role="status">Opening your workspace…</p>
      {/if}
    </div>
  </main>
{:else if operations && host?.operations}
  <Operations
    close={() => {
      operations = false
      void load()
    }}
  />
{:else if building && draft && 'id' in draft && host}
  {#key draft.id}
    <Builder
      project={draft}
      {appearancePicker}
      {host}
      {firstPrompt}
      {home}
      signedIn={!!account}
      showServices={(project, published) => services.open(project, published)}
      showUsage={() => usage.open()}
      showNetwork={() => network?.open()}
      saved={(project) => openDraft(project, true)}
    />
  {/key}
{:else}
  <header>
    <button class="brand" onclick={home} aria-label="Lumi home">
      <img src="/lumi.svg" alt="" />lumi
    </button>
    <div class="workspace-actions">
      {@render appearancePicker()}
      {#if host?.operations}
        <button
          class="usage-link"
          aria-label="Operations"
          title="Operations"
          onclick={() => {
            operations = true
            window.scrollTo(0, 0)
          }}
        >
          <Activity size={17} /><span>Operations</span>
        </button>
      {/if}
      {#if host?.vm}
        <button
          class="usage-link"
          aria-label="Connections"
          title="Connections"
          onclick={() => connections?.open()}
        >
          <Plug size={17} /><span>Connections</span>
        </button>
        <button
          class="usage-link"
          aria-label="Network"
          title="Network"
          onclick={() => network?.open()}
        >
          <Network size={17} /><span>Network</span>
        </button>
      {/if}
      <button class="usage-link" aria-label="Usage" title="Usage" onclick={() => usage.open()}>
        <ChartNoAxesColumn size={17} /><span>Usage</span>
      </button>
      <button class="status" onclick={() => modal?.showModal()}>
        <span class={{ ready: !!host }}></span><b>
          {account?.name ?? 'Local workspace'}
        </b><ChevronDown size={15} />
      </button>
    </div>
  </header>
  <ConnectionsDialog bind:this={connections} local={!account} />
  <dialog bind:this={modal}>
    <div class="dialog-title">
      <Monitor size={21} />{account ? 'Your workspace' : 'Local workspace'}<button
        aria-label="Close"
        onclick={() => modal?.close()}
      >
        <X size={20} />
      </button>
    </div>
    {#if account}
      <p>Signed in as <strong>{account.name}</strong>.</p>
      <details class="identity"><summary>Lumi user ID</summary><code>{account.id}</code></details>
    {:else}
      <p>Your drafts are stored on this server. Anyone using this local workspace can see them.</p>
    {/if}
    {#if host}
      <dl>
        <dt>Lumi</dt>
        <dd>{host.version}</dd>
        <dt>SQLite</dt>
        <dd>{host.sqlite}</dd>
        <dt>SmolVM</dt>
        <dd>{host.vm ? host.vm.status : 'Not included'}</dd>
        <dt>Coding agent</dt>
        <dd>{host.agent.ready ? host.agent.model : 'Unavailable'}</dd>
      </dl>
      {#if host.agent.reason}<p class="reason">{host.agent.reason}</p>{/if}
    {:else}
      <button class="primary" onclick={load}>Reconnect</button>
    {/if}
    {#if account}
      <div class="signout">
        <button onclick={signOut}><LogOut size={17} />Sign out</button>
        <p>
          This signs you out of Lumi and your apps. You’ll stay signed in to your identity provider.
        </p>
        {#if signoutFailed}<p role="alert">Could not sign out. Please try again.</p>{/if}
      </div>
    {/if}
  </dialog>

  {#if draft}
    <main class="detail">
      <button class="back" onclick={home} disabled={busy}>
        <ArrowLeft size={17} /> My workspace
      </button>
      <div class="editor">
        <form
          class="panel fields"
          onsubmit={(e) => {
            e.preventDefault()
            if (draft) void save(draft)
          }}
        >
          <h1>App brief</h1>
          <BriefFields
            bind:title={draft.title}
            bind:description={draft.description}
            bind:starter={draft.starter}
            disabled={busy}
            onPick={() => {
              examples ??= preview()
            }}
          />
          <button class="primary" disabled={!dirty || !draft.title.trim() || busy}>
            {busy ? 'Saving…' : dirty ? 'Save draft' : 'Draft saved'}
          </button>
          {#if 'id' in draft}<small>
              Revision {draft.revision} · {dirty ? 'Unsaved changes' : 'Saved locally'}
            </small>{/if}
          {#if host?.agent.ready || ('id' in draft && !dirty)}
            <button
              class="status"
              type="button"
              disabled={busy || !draft.title.trim()}
              onclick={() => {
                if (!draft) return
                if (dirty || !('id' in draft)) void save(draft, host?.agent.ready)
                else openDraft(draft, true)
              }}
            >
              {dirty ? 'Save and build' : 'Open builder'}
              <ArrowRight size={16} />
            </button>
          {/if}
          {#if error}<p role="alert">{error}</p>{/if}
        </form>
        <section class="panel preview">
          {#if draft.starter === 'blank'}
            <div class="blank">
              <img src="/lumi.svg" alt="" />
              <h2>{draft.title || 'Untitled app'}</h2>
              <p>
                Choose a starter to see an example. {host?.agent.ready
                  ? 'Open the builder to work with Lumi.'
                  : host?.agent.reason}
              </p>
            </div>
          {:else}
            <small>Starter preview · Sample data</small>
            <h2>{draft.title || 'Untitled app'}</h2>
            {#await examples}<p>Loading preview…</p>
            {:then module}
              {#if module}{const Preview = $derived(module.default)}<Preview
                  type={draft.starter}
                  {dark}
                />{/if}
            {:catch}<p role="alert">
                Could not load this preview. Reload Lumi to try again.
              </p>{/await}
          {/if}
        </section>
      </div>
    </main>
  {:else}
    <main class="home">
      <section class="hero">
        <h1>What will you <em>build?</em></h1>
        <p>Start with an idea or explore a template.</p>
        <form class="composer" onsubmit={create}>
          <Mascot />
          <textarea
            aria-label="App idea"
            maxlength="4000"
            placeholder="Describe the app you have in mind…"
            rows="3"
            bind:value={idea}
            disabled={busy}
            onkeydown={(e) => {
              if (e.key === 'Enter' && (e.ctrlKey || e.metaKey))
                e.currentTarget.form?.requestSubmit()
            }}></textarea>
          <div class="actions">
            <label class="pick">
              <FileText size={16} />{starter === 'blank'
                ? 'Blank app'
                : templates[starter].title}<ChevronDown size={15} />
              <select aria-label="Starter" bind:value={starter} disabled={busy}>
                <option value="blank">Blank app</option>
                {#each choices as id}<option value={id}>{templates[id].title}</option>{/each}
              </select>
            </label>
            <button disabled={busy || !idea.trim()} class="primary">
              {busy ? 'Saving…' : host?.agent.ready ? 'Build app' : 'Create draft'}<ArrowRight
                size={18}
              />
            </button>
          </div>
        </form>
        {#if error}<p role="alert">{error} <button onclick={load}>Retry</button></p>{/if}
      </section>
      {#if account && host?.vm}
        {#key catalog}<PublishedApps />{/key}
      {/if}
      {#if projects.length}
        <VersionsDialog bind:this={versions} />
        <section class="drafts">
          <h2>My drafts</h2>
          {#each projects as project (project.id)}
            <div class="draft-row">
              <button
                class="project"
                onclick={() => openDraft(project, host?.agent.ready)}
                disabled={busy}
              >
                <FolderOpen size={20} /><span id={'draft-' + project.id}>
                  {project.title}
                </span><small>
                  Rev. {project.revision}
                </small><ArrowRight size={17} />
              </button>
              <button
                class="draft-history"
                aria-label="Version history"
                aria-describedby={'draft-' + project.id}
                title="Version history"
                disabled={busy}
                onclick={() => versions?.open(project)}
              >
                <History size={17} /><span>History</span>
              </button>
              {#if host?.vm}
                <button
                  class="draft-history"
                  aria-label="Services"
                  aria-describedby={'draft-' + project.id}
                  title="Services"
                  disabled={busy}
                  onclick={() => services.open(project)}
                >
                  <Activity size={17} /><span>Services</span>
                </button>
              {/if}
            </div>
          {/each}
        </section>
      {/if}
      <section class="templates">
        <h2>Start with a template</h2>
        <div class="cards">
          {#each choices as id}
            <button
              class="card"
              onclick={() => openDraft({ ...templates[id], starter: id })}
              disabled={busy}
            >
              <span class={'scene ' + id}>
                <Illustration type={id} /><ArrowUpRight size={19} />
              </span>
              <strong>{templates[id].title}</strong><span>{templates[id].description}</span>
            </button>
          {/each}
        </div>
      </section>
    </main>
  {/if}
{/if}
