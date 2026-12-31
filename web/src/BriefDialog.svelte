<script lang="ts">
  import { X } from '@lucide/svelte'
  import BriefFields from './BriefFields.svelte'
  import { request, type Project } from './workspace'
  let { project, saved }: { project: Project; saved: (project: Project) => void } = $props()
  let draft = $state<Project>()
  let dialog: HTMLDialogElement
  let busy = $state(false)
  let error = $state('')
  export function open() {
    draft = { ...project }
    error = ''
    dialog.showModal()
  }
  async function save() {
    if (!draft || busy) return
    busy = true
    error = ''
    try {
      saved(await request<Project>('projects', draft))
      dialog.close()
    } catch (e) {
      error = (e as Error).message
    } finally {
      busy = false
    }
  }
</script>

<dialog
  bind:this={dialog}
  aria-labelledby="brief-title"
  oncancel={(event) => {
    if (busy) event.preventDefault()
  }}
>
  <div class="dialog-title" id="brief-title">
    App brief
    <button aria-label="Close" disabled={busy} onclick={() => dialog.close()}>
      <X size={20} />
    </button>
  </div>
  {#if draft}
    <form
      class="fields"
      onsubmit={(e) => {
        e.preventDefault()
        void save()
      }}
    >
      <BriefFields
        bind:title={draft.title}
        bind:description={draft.description}
        bind:starter={draft.starter}
        disabled={busy}
      />
      <small>Saving changes the brief Lumi sees on your next message.</small>
      {#if error}<p role="alert">{error}</p>{/if}
      <button class="primary" disabled={busy || !draft.title.trim()}>
        {busy ? 'Saving…' : 'Save brief'}
      </button>
    </form>
  {/if}
</dialog>
