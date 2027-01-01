<script lang="ts">
  import { onMount, tick, type Snippet } from 'svelte'
  import {
    ArrowLeft,
    ArrowUp,
    ChevronDown,
    ChartNoAxesColumn,
    ExternalLink,
    GitFork,
    History,
    PanelRightOpen,
    PictureInPicture2,
    Plug,
    FileText,
    MessageCircle,
    Network,
    RotateCw,
    Square,
    Undo2,
    Upload,
    X,
  } from '@lucide/svelte'
  import BriefDialog from './BriefDialog.svelte'
  import ConnectionsDialog from './ConnectionsDialog.svelte'
  import RuntimePanel from './RuntimePanel.svelte'
  import ErrorReference from './ErrorReference.svelte'
  import VersionsDialog from './VersionsDialog.svelte'
  import PublishDialog from './PublishDialog.svelte'
  import {
    agentTurn,
    pollPreview,
    request,
    projectRequest,
    previewURL,
    RequestError,
    type AppState,
    type ConnectionRequest,
    type Host,
    type Project,
    type Runtime,
    type RuntimeAction,
    type TurnResult,
  } from './workspace'

  let {
    project,
    host,
    firstPrompt,
    home,
    signedIn,
    showServices,
    showUsage,
    showNetwork,
    appearancePicker,
    saved,
  }: {
    project: Project
    host: Host
    firstPrompt: string
    home: () => void
    showServices: (project: Project, published: boolean) => void
    showUsage: () => void
    showNetwork: () => void
    appearancePicker: Snippet
    signedIn: boolean
    saved: (project: Project) => void
  } = $props()

  let agent = $derived(host.agent)
  let hasVM = $derived(host.agent.ready || host.vm?.status === 'KVM accessible')
  let app = $state<AppState>()
  let text = $state('')
  const promptLimit = 6000
  let composer = $state<HTMLTextAreaElement>()
  let pending = $state('')
  let messages = $state<string[]>([])
  let requests = $state<ConnectionRequest[]>([])
  let progress = $state<string[]>([])
  let error = $state('')
  let errorId = $state<string>()
  let expanded = $state(true)
  let openLog = $state(false)
  let seconds = $state(0)
  let reload = $state(0)
  let sourceVersion = $state(0)
  let controller = $state<AbortController>()
  let stopping = $state(false)
  let thread = $state<HTMLDivElement>()
  let running = $derived(!!controller)
  let brief: BriefDialog
  let connections: ConnectionsDialog
  let versions: VersionsDialog
  let publish = $state<PublishDialog>()

  // Keep the app in its own column (or row on a phone) unless the user
  // specifically chooses the floating chat layout.
  let width = $state(0)
  let height = $state(0)
  let mobile = $derived(width <= 720)
  let overlay = $state(false)
  let floating = $derived(!mobile && overlay)
  let panelWidth = $state(384)
  let panelHeight = $state<number>()
  let minSize = $derived(mobile ? Math.min(185, height * 0.38) : 300)
  let maxSize = $derived(
    mobile ? Math.floor(height * 0.68) : Math.min(760, Math.floor(width * 0.58)),
  )
  let size = $derived(
    Math.round(
      Math.max(minSize, Math.min(maxSize, mobile ? (panelHeight ?? height * 0.41) : panelWidth)),
    ),
  )
  let resizing = $state(false)
  let dragStart = 0

  function setSize(value: number) {
    const next = Math.max(minSize, Math.min(maxSize, value))
    if (mobile) panelHeight = next
    else panelWidth = next
  }

  function resizeKeys(e: KeyboardEvent) {
    const expand = mobile ? 'ArrowUp' : 'ArrowLeft'
    const shrink = mobile ? 'ArrowDown' : 'ArrowRight'
    if (e.key === expand) setSize(size + 24)
    else if (e.key === shrink) setSize(size - 24)
    else if (e.key === 'Home') setSize(minSize)
    else if (e.key === 'End') setSize(maxSize)
    else return
    e.preventDefault()
  }

  let runtime = $state<Runtime>()
  let previewExpired = $state(false)
  let runtimeError = $state('')
  let runtimeErrorId = $state<string>()
  let action = $state<RuntimeAction>()
  let changing = $state<'fork' | 'undo'>()
  let warning = $state('')
  let warningId = $state<string>()
  let mounted = false
  let runtimeToken = 0
  let waiting = $derived(!!changing || !!action || runtime?.state === 'starting')
  let paused = $derived(runtime?.state === 'stopped' || runtime?.state === 'suspended')
  let origin = $derived(previewURL(project.id, host.frameSrc, runtime?.url ?? null))
  // Idle suspension can happen while someone is typing in a static form.
  // Leave that page mounted. Its next request wakes the VM through the proxy.
  let sleepingPage = $state<string>()
  let preview = $derived(
    hasVM
      ? paused || runtime?.state === 'unavailable'
        ? sleepingPage
        : origin
      : '/api/preview/' + project.id + '/index.html',
  )
  // A signed-in app receives its own short-lived launch ticket through the studio.
  // Keep the URL stable between status polls so form input and scroll survive.
  let launch = $derived(signedIn && hasVM && preview ? '/auth/app/' + project.id : preview)
  let issue = $derived(
    runtimeError ||
      runtime?.error ||
      (runtime?.state === 'unavailable' ? 'The app server is unavailable.' : ''),
  )

  async function server(command?: RuntimeAction) {
    if (!mounted || !hasVM || action) return
    const token = ++runtimeToken
    if (command) {
      action = command
      runtimeError = ''
      runtimeErrorId = undefined
    }
    try {
      const state =
        !command && signedIn && preview
          ? await pollPreview(project.id)
          : await projectRequest<Runtime>(
              project.id,
              'runtime',
              command ? { action: command } : undefined,
            )
      if (!mounted || token !== runtimeToken) return
      runtimeErrorId = undefined
      previewExpired = state === null
      if (!state) {
        runtimeError = ''
        return
      }
      sleepingPage = state.state === 'suspended' && command !== 'suspend' ? preview : undefined
      runtime = state
      runtimeError =
        ['active', 'idle'].includes(state.state) &&
        !previewURL(project.id, host.frameSrc, state.url)
          ? 'Lumi could not open this app at its own address.'
          : ''
      if (command && ['restart', 'network-on', 'network-off'].includes(command)) reload++
    } catch (e) {
      if (!mounted || token !== runtimeToken) return
      runtimeError = command ? (e as Error).message : 'Could not check the app server.'
      runtimeErrorId = e instanceof RequestError ? e.traceId : undefined
    } finally {
      if (command) action = undefined
    }
  }

  // Chat and brief edits also change the revision. Keep unfinished input
  // intact unless the source changes or the VM signals a live edit.
  function updateApp(result: TurnResult) {
    app = result.app
    sourceVersion = app.version ?? result.project.revision
    saved(result.project)
  }
  async function install(result: TurnResult) {
    const wake = hasVM && result.app.ready && (!app?.ready || !preview)
    warning = result.warning ?? ''
    warningId = undefined
    updateApp(result)
    if (wake) await server('start')
  }

  async function changeApp(command: 'fork' | 'undo') {
    if (!app || running || waiting) return
    changing = command
    warning = ''
    warningId = undefined
    try {
      const result = await projectRequest<TurnResult>(project.id, command, {
        revision: project.revision,
      })
      if (!mounted) return
      // Opening another project remounts the studio, including its runtime,
      // chat and preview. Undo keeps this project's chat and unsent prompt.
      if (command === 'fork') saved(result.project)
      else await install(result)
    } catch (e) {
      warning =
        e instanceof RequestError
          ? e.message
          : 'Could not reach Lumi. Reopen your project to check the latest version.'
      warningId = e instanceof RequestError ? e.traceId : undefined
    } finally {
      changing = undefined
    }
  }

  async function reconnect() {
    if (!app?.ready || !preview) return
    await server('start')
    reload++
  }

  onMount(() => {
    mounted = true
    let poll: ReturnType<typeof setInterval> | undefined
    void request<AppState>('projects/' + project.id + '/app')
      .then(async (data) => {
        if (!mounted) return
        app = data
        sourceVersion = app.version ?? project.revision
        if (hasVM) {
          if (data.ready) await server('start')
          else if (!firstPrompt) void server()
          if (!mounted) return
          poll = setInterval(() => {
            if (document.visibilityState === 'visible' && !running && !changing) void server()
          }, 15000)
        }
        if (firstPrompt) await send(firstPrompt)
        else if (!data.ready && !data.history.length) text = project.description || project.title
        else await scroll()
      })
      .catch((e) => {
        error = 'Could not read this project. Reopen it to try again.'
        errorId = e instanceof RequestError ? e.traceId : undefined
      })
    return () => {
      mounted = false
      clearInterval(poll)
      controller?.abort()
    }
  })
  async function scroll() {
    await tick()
    if (thread) thread.scrollTop = thread.scrollHeight
  }

  async function draftFix(prompt: string) {
    expanded = true
    text = text ? text + '\n\n' + prompt : prompt
    await scroll()
    composer?.focus()
    composer?.setSelectionRange(text.length, text.length)
  }

  // Stop disconnects this browser before the guest finishes cleaning up.
  // Reload only after the edit lock is released. A save already in progress
  // can still succeed, in which case the next message needs its new revision.
  async function savedDespiteStop(prompt: string) {
    const signal = AbortSignal.timeout(15000)
    const get = <T,>(path: string) => request<T>('projects' + path, undefined, signal)
    while (mounted && (await get<Runtime>('/' + project.id + '/runtime')).editing) {
      await new Promise((resolve) => setTimeout(resolve, 350))
    }
    if (!mounted) return false
    const latest = (await get<Project[]>('')).find((p) => p.id === project.id)
    if (!latest || latest.revision <= project.revision) return false
    const updated = await get<AppState>('/' + project.id + '/app')
    const message = updated.history[app?.history.length ?? 0]
    if (mounted) await install({ project: latest, app: updated })
    return message?.role === 'user' && message.content === prompt
  }

  async function send(prompt: string) {
    prompt = prompt.trim()
    if (!agent.ready || !app || !prompt || running || waiting) return
    const ctrl = new AbortController()
    controller = ctrl
    pending = prompt
    text = ''
    error = ''
    errorId = undefined
    warning = ''
    warningId = undefined
    openLog = false
    progress = []
    messages = []
    requests = []
    seconds = 0
    let refreshed = false
    const start = Date.now()
    const timer = setInterval(() => (seconds = Math.floor((Date.now() - start) / 1000)), 1000)
    try {
      await scroll()
      for await (const event of agentTurn(project, prompt, ctrl.signal)) {
        if ('activity' in event) progress.push(event.activity)
        if ('message' in event) messages.push(event.message)
        if ('refresh' in event && app.ready && preview) {
          refreshed = true
          reload++
        }
        if ('connectionRequest' in event) requests.push(event.connectionRequest)
        if ('project' in event) {
          if (event.app.history.at(-1)?.connectionRequests?.length) requests = []
          await install(event)
        }
        await scroll()
      }
    } catch (e) {
      requests = []
      if (ctrl.signal.aborted && mounted) {
        stopping = true
        progress.push('Stopping…')
        try {
          if (await savedDespiteStop(prompt)) return
        } catch {
          text = prompt
          error =
            'Couldn’t check whether the change was saved. Reopen this project before retrying.'
          return
        }
      }
      if (refreshed) reload++
      text = prompt
      error = ctrl.signal.aborted ? 'Stopped. Your message is ready to edit.' : (e as Error).message
      if (!ctrl.signal.aborted && e instanceof RequestError) errorId = e.traceId
      await scroll()
    } finally {
      clearInterval(timer)
      stopping = false
      controller = undefined
      pending = ''
      messages = []
      await scroll()
    }
  }
</script>

{#snippet reply(content: string)}
  <div class="reply">
    {#each content.split(/(\*\*[^*]+\*\*|`[^`]+`)/g) as chunk}{#if chunk.startsWith('**') && chunk.endsWith('**')}<strong>
          {chunk.slice(2, -2)}
        </strong>{:else if chunk.startsWith('`') && chunk.endsWith('`')}<code>
          {chunk.slice(1, -1)}
        </code>{:else}{chunk}{/if}{/each}
  </div>
{/snippet}

{#snippet connectionCard(item: ConnectionRequest)}
  <div class="connection-card">
    <strong>{item.host}</strong>
    <p>Lumi requested access. Keep your key out of chat.</p>
    <button disabled={running || waiting} onclick={() => connections.open(item)}>
      <Plug size={16} />Review connection
    </button>
  </div>
{/snippet}

<svelte:window bind:innerWidth={width} bind:innerHeight={height} />
<main class={{ studio: true, floating, resizing }} style={'--chat-size:' + size + 'px'}>
  <nav aria-label="App workspace">
    <button
      aria-label="My workspace"
      title="My workspace"
      onclick={home}
      disabled={running || !!changing}
    >
      <ArrowLeft size={18} /><img src="/lumi.svg" alt="" />
    </button>
    <strong>{project.title}</strong>
    {#if hasVM}
      <RuntimePanel
        services={() => showServices(project, false)}
        {runtime}
        error={issue}
        errorId={runtimeErrorId}
        busy={running || !!changing}
        pending={action}
        apply={server}
      />
    {/if}
    <button
      title="Edit brief"
      aria-label="Edit brief"
      disabled={running || waiting}
      onclick={() => brief.open()}
    >
      <FileText size={17} /><span>Brief</span>
    </button>
    {#if app && (app.ready || app.version)}
      <div class="app-tools">
        {#if hasVM}
          <button
            title="Create a separate copy of this app and its records"
            aria-label="Fork"
            disabled={running || waiting}
            onclick={() => changeApp('fork')}
          >
            <GitFork size={17} /><span>Fork</span>
          </button>
          <button
            title={'Undo version ' + sourceVersion + ' and keep your app data'}
            aria-label="Undo"
            disabled={running || waiting || (app.version ?? 0) < 2}
            onclick={() => changeApp('undo')}
          >
            <Undo2 size={17} /><span>Undo</span>
          </button>
        {/if}
        <button
          title="Version history"
          aria-label="Version history"
          disabled={running || waiting}
          onclick={() => versions.open(project)}
        >
          <History size={17} /><span>History</span><small>Version {sourceVersion}</small>
        </button>
        {#if app.ready && preview}
          <button
            class="reload"
            title="Reload app"
            aria-label="Reload app"
            onclick={() => {
              previewExpired = false
              reload++
            }}
          >
            <RotateCw size={17} />
          </button>
          {#if hasVM}
            <a
              title="Open app in new tab"
              aria-label="Open app in new tab"
              href={launch}
              target="_blank"
              rel="noopener"
              referrerpolicy="origin"
            >
              <ExternalLink size={17} />
            </a>
          {/if}
        {/if}
      </div>
    {/if}
    {#if signedIn && hasVM && app}
      <button
        class="publish"
        title="Publish app"
        aria-label="Publish"
        disabled={running || waiting}
        onclick={() => publish?.open()}
      >
        <Upload size={16} />Publish
      </button>
    {/if}
    {@render appearancePicker()}
    <button
      class="toggle"
      aria-label={expanded ? 'Hide chat' : 'Chat'}
      onclick={() => {
        expanded = !expanded
        void scroll()
      }}
      aria-controls={expanded ? 'lumi-chat' : undefined}
      aria-expanded={expanded}
    >
      {#if !expanded && running}<i></i>{:else}<MessageCircle size={17} />{/if}<span>
        {expanded ? 'Hide chat' : 'Chat'}
      </span>
    </button>
    {#if changing}
      <div class="feedback" role="status">
        <i></i>
        {changing === 'fork' ? 'Creating an independent copy…' : 'Undoing the last code change…'}
      </div>
    {:else if previewExpired && preview}
      <div class="feedback" role="status">
        Your session expired. Choose “Open app in new tab” to sign in, then choose “Reload app”.
      </div>
    {:else if warning}
      <div class="feedback">
        <div>
          <p role="alert">{warning}</p>
          <ErrorReference id={warningId} />
        </div>
        <button aria-label="Dismiss" onclick={() => (warning = '')}><X size={17} /></button>
      </div>
    {/if}
  </nav>
  <BriefDialog bind:this={brief} {project} {saved} />
  <ConnectionsDialog
    bind:this={connections}
    {project}
    local={!signedIn}
    network={runtime?.network}
    changed={reconnect}
  />
  <VersionsDialog bind:this={versions} restored={hasVM ? install : undefined} />
  {#if signedIn && hasVM && app}
    <PublishDialog
      services={() => showServices(project, true)}
      fix={agent.ready ? draftFix : undefined}
      remaining={promptLimit - text.length - (text ? 2 : 0)}
      bind:this={publish}
      {project}
      {app}
    />
  {/if}
  <section class="stage">
    {#if app?.ready && preview}
      {#key sourceVersion + ':' + reload}
        <iframe
          title="App preview"
          sandbox={hasVM
            ? 'allow-scripts allow-same-origin allow-forms allow-modals allow-downloads'
            : 'allow-scripts'}
          src={launch}
        ></iframe>
      {/key}
    {:else}
      <div class="placeholder">
        <img src="/lumi.svg" alt="" class={{ working: running || waiting }} />
        {#if app?.ready && hasVM}
          {#if waiting && !changing}
            <h2>Starting your app…</h2>
            <p>Getting the app server ready.</p>
          {:else}
            <h2>
              {paused
                ? runtime?.state === 'suspended'
                  ? 'Your app is sleeping'
                  : 'Your app is stopped'
                : 'Couldn’t open your app'}
            </h2>
            {#if issue}
              <p role="alert">{issue}</p>
              <ErrorReference id={runtimeErrorId} />
            {/if}
            <button class="primary" disabled={running || waiting} onclick={() => server('start')}>
              {paused ? 'Start app' : 'Try again'}
            </button>
          {/if}
        {:else if !app && !error}
          <h2>Opening your project…</h2>
        {:else}
          <h2>{running ? 'Building your app…' : 'Your app will appear here'}</h2>
          <p>
            {running
              ? (progress.at(-1) ?? 'Getting started')
              : agent.ready
                ? 'Tell Lumi what you want to build.'
                : agent.reason}
          </p>
        {/if}
      </div>
    {/if}
  </section>
  {#if expanded}
    <aside id="lumi-chat" aria-label="Lumi chat">
      {#if !floating}
        <!-- A focusable ARIA separator is an adjustable window splitter. -->
        <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
        <div
          class="handle"
          role="separator"
          tabindex="0"
          aria-label="Resize chat"
          aria-controls="lumi-chat"
          aria-orientation={mobile ? 'horizontal' : 'vertical'}
          aria-valuemin={Math.round(minSize)}
          aria-valuemax={maxSize}
          aria-valuenow={size}
          aria-valuetext={size + ' pixels'}
          onkeydown={resizeKeys}
          onpointerdown={(e) => {
            if (e.button !== 0) return
            e.currentTarget.setPointerCapture(e.pointerId)
            dragStart = size + (mobile ? e.clientY : e.clientX)
            resizing = true
          }}
          onpointermove={(e) => {
            if (resizing && e.currentTarget.hasPointerCapture(e.pointerId))
              setSize(dragStart - (mobile ? e.clientY : e.clientX))
          }}
          onlostpointercapture={() => (resizing = false)}
        ></div>
      {/if}
      <div class="heading">
        <img src="/lumi.svg" alt="" />Lumi <small>{agent.model ?? 'Offline'}</small>
        {#if hasVM}
          <button
            aria-label="Connections"
            title="Connections"
            disabled={running || waiting}
            onclick={() => connections.open()}
          >
            <Plug size={17} />
          </button>
        {/if}
        <button aria-label="Usage" title="Usage" onclick={showUsage}>
          <ChartNoAxesColumn size={17} />
        </button>
        {#if !mobile}
          <button
            aria-label={floating ? 'Dock chat' : 'Float chat'}
            title={floating ? 'Dock chat' : 'Float chat'}
            onclick={() => (overlay = !overlay)}
          >
            {#if floating}<PanelRightOpen size={17} />{:else}<PictureInPicture2 size={17} />{/if}
          </button>
        {/if}
        <button aria-label="Collapse chat" title="Collapse chat" onclick={() => (expanded = false)}>
          <ChevronDown size={20} />
        </button>
      </div>
      <div class="thread" bind:this={thread} role="log">
        {#each app?.history ?? [] as message}
          {#if message.role === 'user'}<div class="question">{message.content}</div>
          {:else}
            {@render reply(message.content)}
            {#each message.connectionRequests ?? [] as item}{@render connectionCard(item)}{/each}
            {#each message.portRequests ?? [] as item}
              <div class="connection-card">
                <strong>Port requested for {item.service}</strong>
                <p>{item.protocol.toUpperCase()} {item.port} · {item.reason}</p>
                <button onclick={showNetwork}><Network size={16} />View in Network</button>
              </div>
            {/each}
          {/if}
        {/each}
        {#if app && !app.history.length && !pending}
          <p>
            {agent.ready
              ? app.ready
                ? 'Tell Lumi what you’d like to change.'
                : 'I’ve got your brief. Send it as it is, or add a little more detail.'
              : agent.reason}
          </p>
        {/if}
        {#if app?.history.length && !agent.ready}<small>{agent.reason}</small>{/if}
        {#if pending}
          <div class="question">{pending}</div>
          {#each messages as message}{@render reply(message)}{/each}
        {/if}
        {#each requests as item}{@render connectionCard(item)}{/each}
        {#if progress.length}
          <button
            class="activity"
            aria-expanded={openLog}
            onclick={() => {
              openLog = !openLog
              void scroll()
            }}
          >
            {#if running}<i></i>{progress.at(-1)}{:else}Activity{/if} · {seconds}s <ChevronDown
              size={14}
            />
          </button>
          {#if openLog}<ul>
              {#each progress as item}<li>{item}</li>{/each}
            </ul>{/if}
        {/if}
        {#if error}
          <div>
            <p role="alert">{error}</p>
            <ErrorReference id={errorId} />
          </div>
        {/if}
      </div>
      <form
        onsubmit={(e) => {
          e.preventDefault()
          void send(text)
        }}
      >
        <textarea
          aria-label="Message Lumi"
          placeholder={running
            ? 'Lumi is working…'
            : app?.ready
              ? 'Ask for a change…'
              : 'Describe your app…'}
          rows="3"
          maxlength={promptLimit}
          bind:this={composer}
          bind:value={text}
          disabled={running || !!changing || !agent.ready || !app}
          onkeydown={(e) => {
            if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) {
              e.preventDefault()
              void send(text)
            }
          }}></textarea>
        {#if running}
          <button
            type="button"
            aria-label="Stop"
            title="Stop"
            disabled={stopping}
            onclick={() => controller?.abort()}
          >
            <Square fill="currentColor" size={12} />
          </button>
        {:else}
          <button
            type="submit"
            aria-label="Send"
            title="Send"
            disabled={!text.trim() || !agent.ready || !app || waiting}
          >
            <ArrowUp size={18} />
          </button>
        {/if}
      </form>
    </aside>
  {/if}
</main>

<style>
  .studio {
    width: 100%;
    max-width: none;
    height: 100dvh;
    padding: 0;
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto;
    grid-template-rows: auto minmax(0, 1fr);
    position: relative;
    overflow: hidden;
    --chrome: light-dark(#fffdfb, #211b27);
    background: var(--page);
  }
  nav,
  .heading {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  nav {
    grid-column: 1/-1;
    flex-wrap: wrap;
    min-width: 0;
    padding: 10px 20px;
    border-bottom: 1px solid var(--line);
    background: var(--chrome);
    font-size: 14px;
  }
  nav strong {
    flex: 1 1 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    min-width: 0;
    margin-right: auto;
  }
  nav button:not(.toggle) span,
  .activity,
  .thread ul {
    font-size: 13px;
    font-weight: 500;
    color: var(--muted);
  }
  nav span,
  .app-tools small {
    white-space: nowrap;
  }
  .app-tools,
  .feedback {
    display: flex;
    align-items: center;
  }
  .app-tools {
    gap: 4px;
    border-left: 1px solid var(--line);
    padding-left: 8px;
  }
  .app-tools button {
    gap: 6px;
  }
  .app-tools small {
    font-size: 12px;
    padding: 2px 7px;
    border-radius: 20px;
    background: var(--subtle);
  }
  .feedback {
    order: 2;
    flex-basis: 100%;
    min-width: 0;
    gap: 10px;
    padding: 6px 10px;
    font-size: 14px;
    border-radius: 10px;
    background: var(--subtle);
    overflow-wrap: anywhere;
  }
  .feedback p {
    font-size: inherit;
    color: inherit;
  }
  .feedback button {
    margin-left: auto;
  }
  button,
  nav a {
    padding: 8px;
    border-radius: 10px;
    flex-shrink: 0;
  }
  nav a {
    display: flex;
    align-items: center;
    color: inherit;
  }
  button:hover:enabled,
  nav a:hover {
    background: var(--hover);
  }
  button:disabled {
    opacity: 0.5;
  }
  nav img,
  .heading img {
    width: 26px;
  }
  button.toggle,
  form button {
    background: var(--ink);
    color: var(--on-ink);
  }
  .toggle {
    padding: 10px 14px;
    white-space: nowrap;
  }
  button.publish {
    font-size: 13px;
    gap: 6px;
    color: var(--accent);
    background: var(--subtle);
    border: 1px solid var(--border);
    padding-inline: 11px;
  }
  .toggle:hover:enabled,
  form button:hover:enabled,
  .placeholder .primary:hover:enabled {
    background: var(--ink-hover);
  }
  .stage {
    grid-row: 2;
    grid-column: 1;
    min-height: 0;
    min-width: 0;
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    grid-template-rows: minmax(0, 1fr);
    place-items: center;
    background:
      radial-gradient(ellipse at 26% 40%, light-dark(#f6eaff80, #51386250), transparent 70%),
      var(--page);
  }
  iframe {
    display: block;
    border: 0;
    width: 100%;
    height: 100%;
    /* Match the app in its own tab, independent of Lumi's appearance. */
    color-scheme: light dark;
    background: white;
  }
  .placeholder {
    text-align: center;
    padding: 24px;
    overflow: auto;
    max-height: 100%;
    overflow-wrap: anywhere;
  }
  .placeholder .primary {
    margin-top: 16px;
    padding-inline: 18px;
  }
  .placeholder img {
    width: 65px;
  }
  h2 {
    margin: 12px auto;
    font:
      550 clamp(24px, 3vw, 38px) Fraunces,
      serif;
  }
  aside {
    grid-row: 2;
    grid-column: 2;
    display: flex;
    flex-direction: column;
    min-height: 0;
    width: var(--chat-size);
    border-left: 1px solid var(--line);
    background: var(--chrome);
    position: relative;
  }
  .floating aside {
    grid-area: auto;
    position: absolute;
    bottom: 22px;
    right: 22px;
    width: min(384px, calc(100% - 44px));
    height: min(630px, calc(100% - 106px));
    border-radius: 22px;
    box-shadow:
      0 10px 50px light-dark(#43183b21, #09040e80),
      0 2px 8px var(--shadow);
    border: 1px solid var(--line);
  }
  .handle {
    position: absolute;
    left: 0;
    top: 0;
    display: grid;
    place-items: center;
    width: 12px;
    height: 100%;
    cursor: ew-resize;
    touch-action: none;
    z-index: 1;
  }
  .handle::before {
    content: '';
    width: 4px;
    height: 40px;
    border-radius: 999px;
    background: light-dark(#d5c4d0, #806b89);
  }
  .handle:hover::before,
  .handle:focus-visible::before,
  .resizing .handle::before {
    background: var(--accent);
  }
  .resizing {
    user-select: none;
    cursor: ew-resize;
  }
  .resizing iframe {
    pointer-events: none;
  }
  .heading {
    padding: 10px 14px 10px 20px;
    border-bottom: 1px solid var(--line);
    font-weight: 760;
  }
  .heading small {
    margin-right: auto;
    font-size: 12px;
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
  }
  .thread {
    padding: 18px;
    flex: 1;
    min-height: 0;
    overflow: auto;
    display: flex;
    flex-direction: column;
    gap: 17px;
    font-size: 14px;
    line-height: 1.52;
    overflow-wrap: anywhere;
  }
  .question,
  .reply {
    white-space: pre-wrap;
  }
  .question {
    align-self: end;
    padding: 10px 14px;
    border-radius: 17px 17px 4px;
    background: light-dark(#f7e7f1, #4c3048);
    max-width: 92%;
  }
  .connection-card {
    padding: 12px;
    border: 1px solid var(--line);
    border-radius: 14px;
    background: var(--subtle);
  }
  .connection-card p {
    margin: 5px 0 10px;
    font-size: 13px;
  }
  .connection-card button {
    border: 1px solid var(--border);
    background: var(--panel);
    padding-inline: 12px;
  }
  code {
    background: var(--subtle);
    border-radius: 4px;
    padding: 1px 3px;
  }
  .activity {
    align-self: start;
    padding: 3px;
    text-align: left;
    justify-content: start;
  }
  .thread ul {
    margin: -10px 0 0 12px;
    padding-left: 8px;
  }
  .thread li {
    margin: 5px 0;
  }
  i {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: var(--accent);
    flex: none;
  }
  form {
    position: relative;
    margin: 0 12px 12px;
    border: 1px solid var(--border);
    border-radius: 16px;
    overflow: hidden;
    background: var(--panel);
  }
  form:focus-within {
    border-color: var(--focus-border);
    box-shadow: 0 0 0 3px var(--focus-ring);
  }
  textarea {
    padding: 14px 54px 12px 14px;
    display: block;
    width: 100%;
    resize: none;
    background: none;
    outline: none;
    border: none;
    font-size: 15px;
    line-height: 1.5;
  }
  form button {
    position: absolute;
    right: 10px;
    bottom: 10px;
    width: 35px;
    height: 35px;
    border-radius: 50%;
  }
  @media (prefers-reduced-motion: no-preference) {
    i,
    .working {
      animation: breathe 1.5s ease-in-out infinite alternate;
    }
  }
  @keyframes breathe {
    to {
      opacity: 0.5;
      transform: scale(0.9);
    }
  }
  @media (max-width: 1020px) {
    nav {
      padding-inline: 10px;
      gap: 4px;
    }
    .app-tools small,
    nav > button:not(.toggle) span,
    nav img {
      display: none;
    }
  }
  @media (min-width: 721px) and (max-width: 820px) {
    .toggle span,
    nav:has(.publish) .app-tools span {
      display: none;
    }
  }
  @media (max-width: 720px) {
    .studio {
      grid-template-columns: minmax(0, 1fr);
      grid-template-rows: auto minmax(0, 1fr) auto;
    }
    nav {
      gap: 1px;
      padding: 6px;
    }
    .app-tools {
      order: 1;
      flex-basis: 100%;
      border-left: 0;
      padding-left: 0;
    }
    .app-tools .reload {
      margin-left: auto;
    }
    .app-tools button {
      gap: 5px;
    }
    nav button,
    nav a {
      min-height: 40px;
      padding: 8px;
    }
    button.publish {
      padding-inline: 8px;
      margin-inline: 2px;
    }
    .toggle {
      padding: 8px 10px;
      gap: 5px;
      font-size: 13px;
    }
    .placeholder {
      padding: 12px;
    }
    .placeholder img {
      width: 36px;
    }
    aside {
      grid-column: 1;
      grid-row: 3;
      border-left: 0;
      border-top: 1px solid var(--line);
      width: 100%;
      height: var(--chat-size);
    }
    .handle {
      height: 16px;
      width: 100%;
      top: 0;
      left: 0;
      cursor: ns-resize;
    }
    .handle::before {
      width: 40px;
      height: 4px;
    }
    .resizing {
      cursor: ns-resize;
    }
    .heading {
      padding: 10px 10px 4px 16px;
    }
    .thread {
      padding: 12px 16px;
    }
    textarea {
      font-size: 16px;
      max-height: 75px;
    }
    form {
      margin-bottom: max(10px, env(safe-area-inset-bottom));
    }
  }
  @media (max-width: 440px) {
    .toggle span {
      display: none;
    }
  }
  @media (max-height: 460px) {
    .heading {
      padding-block: 5px 0;
    }
    textarea {
      height: 50px;
    }
    form button {
      bottom: 8px;
    }
    form {
      margin-bottom: 5px;
    }
    .thread {
      padding-block: 4px;
    }
    .placeholder img {
      display: none;
    }
  }
</style>
