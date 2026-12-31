import { expect, test, type Page } from '@playwright/test'
import { readFile, readdir, rename } from 'node:fs/promises'
import { join } from 'node:path'
import { agentFixture, call, json, say, secret, type Project } from './agent-fixture'

// The published tree must keep the executable bit and the image, while
// private files and the draft's access grants stay on the draft VM.
const build = String.raw`set -e
test -n "$READINGS_TOKEN"
echo '<h1>First</h1>' > index.html
printf '\000\377\005' > asset.png
echo private > /data/draft-only
echo private > draft-only.txt
printf 'draft-only.txt\ninstalled.txt\nreleases.txt\n' > .gitignore
echo '{"install":"./setup.sh"}' > lumi.json
cat > setup.sh <<'SH'
#!/bin/sh
set -e
test -z "$READINGS_TOKEN"
test ! -e "$HOME/.lumi-agent/session.jsonl"
test ! -e /data/draft-only
test ! -e draft-only.txt
git for-each-ref --format='%(objectname)' refs/lumi/releases > releases.txt
echo installed > installed.txt
SH
chmod +x setup.sh`

async function savedRelease(dir: string, id: string) {
  const { DatabaseSync } = await import('node:sqlite')
  const db = new DatabaseSync(join(dir, 'lumi.sqlite3'), { readOnly: true })
  try {
    expect(
      db.prepare("SELECT 1 FROM pragma_table_info('publications') WHERE name='bundle'").get(),
    ).toBeUndefined()
    const row = db
      .prepare(
        `SELECT p.release_commit, v.commit_id
      FROM publications p JOIN app_versions v ON v.project=p.project AND v.version=p.version
      WHERE p.id=? AND p.active=1`,
      )
      .get(id)
    expect(row?.release_commit).toMatch(/^[0-9a-f]{40}$/)
    expect(row?.release_commit).not.toBe(row?.commit_id)
    return String(row?.release_commit)
  } finally {
    db.close()
  }
}

async function draftDisk(dir: string, project: Project) {
  const root = join(dir, 'machines/c/smolvm/vms')
  const name = 'lumi-' + project.id
  for (const vm of await readdir(root, { withFileTypes: true })) {
    if (!vm.isDirectory() || vm.name.startsWith('.')) continue
    if ((await readFile(join(root, vm.name, 'name'), 'utf8')).trim() === name) {
      return join(root, vm.name, 'overlay.raw')
    }
  }
  throw Error('Missing draft disk in the temporary workspace')
}

async function save(page: Page, key: string) {
  expect(
    await page.evaluate(async (key) => {
      const response = await fetch('/lumi/storage?key=' + key, {
        method: 'PUT',
        body: JSON.stringify(key),
      })
      return response.status
    }, key),
  ).toBe(204)
}

async function inspect(page: Page, heading: string, keys: string[]) {
  await expect(page.getByRole('heading')).toHaveText(heading)
  expect(await page.evaluate(async () => (await fetch('/lumi/storage')).json())).toEqual(keys)
  for (const key of keys) {
    expect(
      await page.evaluate(async (key) => (await fetch('/lumi/storage?key=' + key)).json(), key),
    ).toBe(key)
  }
  expect(
    await page.evaluate(async () =>
      Array.from(new Uint8Array(await (await fetch('/asset.png')).arrayBuffer())),
    ),
  ).toEqual([0, 255, 5])
  return page.evaluate(async () => (await fetch('/lumi/auth/me')).json())
}

test('a published app shares a stable address and records while edits stay private', async ({
  page,
  browser,
  request,
}) => {
  const { dir, auth, base, owner, path, data, command, runtime, turn, restart, close } =
    await agentFixture(page)
  const bob = await browser.newPage()
  const catalog = base + '/api/published'
  try {
    await restart()
    await page.goto(base + '/auth/login')
    const title = 'Garden log'
    const project: Project = await json(
      await owner.post(base + '/api/projects', {
        data: { title, description: 'Private instructions', starter: 'blank' },
      }),
    )
    const draft = path(project)
    const publication = () => owner.get(draft + '/publication').then(json)
    expect(await publication()).toBeNull()
    expect((await request.get(catalog)).status()).toBe(401)
    await json(
      await owner.post(base + '/api/connections', {
        data: { name: 'READINGS_TOKEN', host: 'api.example.com', secret, projectId: project.id },
      }),
    )
    const stale = data(project)
    await turn(
      project,
      'My private chat',
      () => call('bash', { command: build }),
      () => say('Ready.'),
    )
    await page.goto(base + '/auth/app/' + project.id, { timeout: 120000 })
    const aliceDraft = await inspect(page, 'First', [])
    await save(page, 'private')
    expect((await owner.post(draft + '/publish', { data: stale })).status()).toBe(409)
    const first = await command(project, 'publish')
    expect(first).toMatchObject({ id: expect.any(String), version: 1, title, active: true })
    expect(first.id).not.toBe(project.id)
    expect(await publication()).toEqual(first)
    const firstCommit = await savedRelease(dir, first.id)
    const link = base + '/auth/app/' + first.id
    const origin = 'http://' + first.id + '.localhost:' + auth.port
    expect((await request.get(origin + '/asset.png')).status()).toBe(401)
    const entry = { id: first.id, title, version: 1, publishedAt: expect.any(Number) }
    expect(await owner.get(catalog).then(json)).toEqual([{ ...entry, mine: true }])

    auth.username = 'Bob'
    await bob.goto(base + '/auth/login')
    const reader = bob.request
    expect(await reader.get(catalog).then(json)).toEqual([{ ...entry, mine: false }])
    expect(await reader.get(base + '/api/projects').then(json)).toEqual([])
    expect((await reader.get(base + '/auth/app/' + project.id, { maxRedirects: 0 })).status()).toBe(
      404,
    )
    // Neither the original ID nor the published ID gives a reader edit access.
    for (const id of [project.id, first.id]) {
      const root = base + '/api/projects/' + id
      for (const action of ['app', 'versions', 'publication', 'forwards', 'connections']) {
        expect((await reader.get(root + '/' + action)).status(), action).toBe(404)
      }
      for (const action of ['agent', 'runtime', 'fork', 'publish', 'unpublish']) {
        const attempt = await reader.post(root + '/' + action, {
          data: { ...data(project), prompt: 'Edit the app', action: 'stop' },
        })
        expect(attempt.status(), action).toBe(404)
      }
    }
    await bob.goto(link, { timeout: 120000 })
    expect(bob.url()).toBe(origin + '/')
    const bobIdentity = await inspect(bob, 'First', [])
    expect(bobIdentity).toMatchObject({ name: 'Bob', authenticated: true, id: expect.any(String) })
    expect(await bob.evaluate(async () => (await fetch('/installed.txt')).text())).toBe(
      'installed\n',
    )
    await save(bob, 'shared')
    await page.goto(link)
    const aliceLive = await inspect(page, 'First', ['shared'])
    expect(aliceLive.name).toBe('Alice')
    expect(new Set([aliceDraft.id, aliceLive.id, bobIdentity.id]).size).toBe(3)

    await turn(
      project,
      'Change the heading',
      () => call('write', { path: 'index.html', content: '<h1>Second</h1>' }),
      () => say('Changed.'),
    )
    await page.goto(base + '/auth/app/' + project.id)
    await inspect(page, 'Second', ['private'])
    await bob.reload()
    await inspect(bob, 'First', ['shared'])

    // Let the candidate install and start, then reject the host's transaction.
    const { DatabaseSync } = await import('node:sqlite')
    const db = new DatabaseSync(join(dir, 'lumi.sqlite3'))
    try {
      db.exec(`CREATE TRIGGER reject_publication BEFORE UPDATE ON publications
        BEGIN SELECT RAISE(ABORT, 'fixture'); END`)
      const rejected = await owner.post(draft + '/publish', {
        data: data(project),
        timeout: 180000,
      })
      expect(rejected.status()).toBe(500)
      db.exec('DROP TRIGGER reject_publication')
    } finally {
      db.close()
    }
    expect(await publication()).toEqual(first)
    expect(await savedRelease(dir, first.id)).toBe(firstCommit)
    await bob.reload({ timeout: 120000 })
    expect(await inspect(bob, 'First', ['shared'])).toEqual(bobIdentity)

    expect(await command(project, 'publish')).toMatchObject({ id: first.id, version: 2 })
    const secondCommit = await savedRelease(dir, first.id)
    expect(secondCommit).not.toBe(firstCommit)
    await bob.reload()
    expect(await inspect(bob, 'Second', ['shared'])).toEqual(bobIdentity)
    const refs = await bob.evaluate(async () =>
      (await (await fetch('/releases.txt')).text()).trim().split('\n'),
    )
    expect(refs).toEqual(expect.arrayContaining([firstCommit, secondCommit]))

    await turn(
      project,
      'Break the draft',
      () => call('write', { path: 'lumi.json', content: '{"start":"exit 1"}' }),
      () => say('The app needs repair.'),
    )
    const failed = await owner.post(draft + '/publish', { data: data(project), timeout: 180000 })
    expect(failed.status()).toBe(409)
    expect(await publication()).toMatchObject({ id: first.id, version: 2, active: true })
    expect(await savedRelease(dir, first.id)).toBe(secondCommit)
    await bob.reload({ timeout: 120000 })
    await inspect(bob, 'Second', ['shared'])

    await page.goto('about:blank')
    await bob.goto('about:blank')
    // Reopen the saved link from a cold start with the draft disk unavailable.
    expect(await runtime(project, 'stop')).toMatchObject({ state: 'stopped' })
    const disk = await draftDisk(dir, project)
    const offline = join(dir, 'offline-draft.raw')
    await rename(disk, offline)
    try {
      await restart()
      await bob.goto(link, { timeout: 120000 })
      expect(bob.url()).toBe(origin + '/')
      expect(await inspect(bob, 'Second', ['shared'])).toEqual(bobIdentity)
      expect(await savedRelease(dir, first.id)).toBe(secondCommit)
    } finally {
      await rename(offline, disk)
    }
    auth.username = 'Alice'
    await page.goto(base + '/auth/login')
    const ticket = await reader.get(link, { maxRedirects: 0 })
    expect(ticket.status()).toBe(303)
    expect(await command(project, 'unpublish')).toMatchObject({ id: first.id, active: false })
    expect(await reader.get(catalog).then(json)).toEqual([])
    expect((await reader.get(link, { maxRedirects: 0 })).status()).toBe(404)
    // Unused launch tickets and existing app cookies must lose access too.
    expect(
      (await reader.get(ticket.headers().location, { maxRedirects: 0 })).status(),
    ).toBeGreaterThanOrEqual(400)
    for (const url of ['/asset.png', '/lumi/storage', '/lumi/auth/me']) {
      const status = await bob.evaluate(async (url) => (await fetch(url)).status, url)
      expect([401, 403, 404], url).toContain(status)
    }

    // Repair the draft, then share it again through the actual studio.
    const { last: restored } = await turn(
      project,
      'Repair the draft',
      () => call('write', { path: 'lumi.json', content: '{"install":"./setup.sh"}' }),
      () => say('Repaired.'),
    )
    await page.goto(base)
    await page.getByRole('button', { name: /Garden log/ }).click()
    await page.getByRole('button', { name: 'Publish', exact: true }).click({ timeout: 60000 })
    const dialog = page.getByRole('dialog', { name: 'Publish app' })
    await dialog.getByRole('button', { name: 'Publish version ' + restored.app.version }).click()
    await expect(dialog.getByRole('link', { name: 'Open published app' })).toHaveJSProperty(
      'href',
      link,
      { timeout: 120000 },
    )
    await bob.goto(base)
    const card = bob.getByRole('link', { name: title })
    await expect(card).toHaveJSProperty('href', link)
    const [app] = await Promise.all([bob.waitForEvent('popup'), card.click()])
    expect(await inspect(app, 'Second', ['shared'])).toEqual(bobIdentity)
    await app.close()
  } finally {
    await bob.close()
    await close()
  }
})
