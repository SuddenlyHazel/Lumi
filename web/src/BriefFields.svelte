<script lang="ts">
  import { templates, type Brief, type Example } from './workspace'
  let {
    title = $bindable(),
    description = $bindable(),
    starter = $bindable(),
    disabled,
    onPick,
  }: Brief & { disabled: boolean; onPick?: () => void } = $props()
</script>

<label>App name<input required maxlength="100" bind:value={title} {disabled} /></label>
<label>
  Description<textarea maxlength="4000" rows="6" bind:value={description} {disabled}></textarea>
</label>
<label>
  Starter<select onchange={onPick} bind:value={starter} {disabled}>
    <option value="blank">Blank app</option>
    {#each Object.keys(templates) as id}<option value={id}>
        {templates[id as Example].title}
      </option>{/each}
  </select>
</label>
