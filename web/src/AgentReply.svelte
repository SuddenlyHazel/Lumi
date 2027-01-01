<script module lang="ts">
  import MarkdownIt from 'markdown-it'

  // Replies are untrusted. Escape HTML and show image descriptions without
  // making requests from the owner's browser.
  const markdown = new MarkdownIt({ html: false, breaks: true })
  markdown.validateLink = (url) => /^(https?:\/\/|mailto:)/i.test(url)
  markdown.renderer.rules.image = (tokens, index) =>
    markdown.utils.escapeHtml(tokens[index].content)
  markdown.renderer.rules.link_open = (tokens, index, options, _env, renderer) => {
    tokens[index].attrSet('target', '_blank')
    tokens[index].attrSet('rel', 'noopener noreferrer')
    return renderer.renderToken(tokens, index, options)
  }
</script>

<script lang="ts">
  let { content }: { content: string } = $props()
</script>

<div class="reply">{@html markdown.render(content)}</div>

<style>
  .reply {
    flex: none;
    min-width: 0;
  }
  .reply :global(:is(p, ul, ol, pre, blockquote, table, h1, h2, h3, h4, h5, h6)) {
    margin: 0.65em 0;
  }
  .reply :global(:is(h1, h2, h3, h4, h5, h6)) {
    font: inherit;
    font-weight: 700;
  }
  .reply :global(h1) {
    font-size: 1.2em;
  }
  .reply :global(h2) {
    font-size: 1.1em;
  }
  .reply :global(:is(ol, ul)) {
    padding-left: 1.5em;
  }
  .reply :global(li + li) {
    margin-top: 0.25em;
  }
  .reply :global(a) {
    color: var(--accent);
    text-decoration: underline;
  }
  .reply :global(code) {
    font-size: 0.92em;
    background: var(--subtle);
    border-radius: 4px;
    padding: 1px 3px;
  }
  .reply :global(pre) {
    background: var(--subtle);
    border: 1px solid var(--line);
    border-radius: 9px;
    padding: 10px;
    overflow-x: auto;
  }
  .reply :global(pre code) {
    padding: 0;
  }
  .reply :global(blockquote) {
    color: var(--muted);
    border-left: 3px solid var(--border);
    padding-left: 0.8em;
  }
  .reply :global(table) {
    display: block;
    overflow-x: auto;
    border-collapse: collapse;
  }
  .reply :global(:is(th, td)) {
    border: 1px solid var(--line);
    padding: 4px 8px;
  }
  .reply > :global(:first-child) {
    margin-top: 0;
  }
  .reply > :global(:last-child) {
    margin-bottom: 0;
  }
</style>
