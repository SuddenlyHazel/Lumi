import { expect, test } from '@playwright/test'
import { readdir, rename, stat } from 'node:fs/promises'
import { join } from 'node:path'
import { agentFixture, call, json, say, secret, type Project } from './agent-fixture'

const connection = { name: 'GITHUB_TOKEN', host: 'api.github.com' }

// Git tracks the binary. The ignored module should survive on the VM disk.
// The random observation only exists in the live Pi journal.
const update = `python3 - <<'PY'
import os, sqlite3, uuid
from pathlib import Path
assert os.environ["READINGS_TOKEN"].startswith("SMOL_PLACEHOLDER_")
cert = Path("/run/smolvm/ca-bundle.pem")
assert cert.stat().st_size > 0
for key in ("SSL_CERT_FILE", "CURL_CA_BUNDLE", "REQUESTS_CA_BUNDLE", "NODE_EXTRA_CA_CERTS"):
    assert os.environ[key] == str(cert), key
with sqlite3.connect("/data/lumi-store.sqlite3") as db:
    assert db.execute("SELECT name FROM records").fetchall() == [("before",)]
Path("index.html").write_text("<h1>Updated</h1>")
Path("asset.png").write_bytes(bytes([0, 255, 5]))
Path("node_modules").mkdir(exist_ok=True)
Path("node_modules/marker.js").write_text("console.log('installed')")
print("observation-" + str(uuid.uuid4()))
PY`

test('edit the running app, undo a broken change and fork an independent project', async ({
  page,
  request,
}) => {
  const { dir, auth, base, owner, path, data, command, runtime, turn, restart, close } =
    await agentFixture(page)
  const app = (p: Project) => owner.get(path(p) + '/app').then(json)
  const checkpointCount = async (p: Project) =>
    (await readdir(join(dir, 'machines/checkpoints', p.id))).filter((name) =>
      name.endsWith('.checkpoint'),
    ).length

  async function save(key: string) {
    const status = await page.evaluate(async (key) => {
      const request = await fetch('/lumi/storage?key=' + key, {
        method: 'PUT',
        body: JSON.stringify(key),
      })
      return request.status
    }, key)
    expect(status).toBe(204)
  }
  async function open(p: Project, heading: string, keys: string[]) {
    const state = await runtime(p, 'start')
    await page.goto(base + '/auth/app/' + p.id, { timeout: 120000 })
    expect(page.url()).toBe(state.url)
    expect(new URL(page.url()).hostname).toBe(p.id + '.localhost')
    await expect(page.getByRole('heading')).toHaveText(heading)
    expect(await page.evaluate(async () => (await fetch('/lumi/storage')).json())).toEqual(keys)
    expect(
      await page.evaluate(
        async (keys) =>
          Promise.all(keys.map(async (key) => (await fetch('/lumi/storage?key=' + key)).json())),
        keys,
      ),
    ).toEqual(keys)
    if (heading !== 'Original') {
      expect(
        await page.evaluate(async () =>
          Array.from(new Uint8Array(await (await fetch('/asset.png')).arrayBuffer())),
        ),
      ).toEqual([0, 255, 5])
    }
  }

  try {
    await restart()
    await page.goto(base + '/auth/login')
    const project: Project = await json(
      await owner.post(base + '/api/projects', {
        data: { title: 'Dashboard', description: '', starter: 'blank' },
      }),
    )
    const saved = await json(
      await owner.post(base + '/api/connections', {
        data: { name: 'READINGS_TOKEN', host: 'api.example.com', secret, projectId: project.id },
      }),
    )
    expect(JSON.stringify(saved)).not.toContain(secret)

    const first = await turn(
      project,
      'Create a dashboard',
      async (input) => {
        expect(input).toContain('api.example.com')
        expect(await checkpointCount(project)).toBe(1)
        return call('write', { path: 'index.html', content: '<h1>Original</h1>' })
      },
      () => say('Ready.'),
    )
    expect(first.last.app.version).toBe(1)
    await open(project, 'Original', [])
    await save('before')
    const stale = data(project)

    let observation = ''
    const updated = await turn(
      project,
      'Make an improvement',
      async () => {
        expect(await checkpointCount(project)).toBe(2)
        return call('bash', { command: update })
      },
      async (input) => {
        observation = input.match(/observation-[a-f0-9-]{36}/)?.[0] ?? ''
        expect(observation, input).not.toBe('')
        // The browser sees a change before the model finishes its answer.
        await page.reload()
        await expect(page.getByRole('heading')).toHaveText('Updated')
        await save('during')
        return say('Updated the dashboard.')
      },
    )
    expect(updated.events).toContainEqual({ refresh: true })
    expect(updated.last.app.version).toBe(2)
    const records = ['before', 'during']
    await open(project, 'Updated', records)
    for (const action of ['undo', 'fork']) {
      const old = await owner.post(path(project) + '/' + action, { data: stale })
      expect(old.status()).toBe(409)
    }
    expect(await app(project)).toEqual(updated.last.app)
    expect(await json(await owner.get(base + '/api/projects'))).toHaveLength(1)

    const broken = await turn(
      project,
      'Try a broken server',
      (input) => {
        expect(input).toContain(observation)
        return call('write', { path: 'lumi.json', content: '{"start":"exit 1"}' })
      },
      () => say('The server needs fixing.'),
    )
    expect(broken.last.app.version).toBe(3)
    expect(broken.last.warning).toBeTruthy()
    expect(await app(project)).toEqual(broken.last.app)
    const undone = await command(project, 'undo')
    project.revision = undone.project.revision
    expect(undone.app.version).toBe(4)
    await open(project, 'Updated', records)

    const fork = await command(project, 'fork')
    const copy: Project = fork.project
    expect(copy.id).not.toBe(project.id)
    expect(fork.app).toMatchObject({ version: 1, history: [], ready: true })
    expect(await app(copy)).toEqual(fork.app)
    expect(await json(await owner.get(path(copy) + '/versions'))).toHaveLength(1)
    expect(await json(await owner.get(path(copy) + '/connections'))).toMatchObject([
      { id: saved.id, enabled: false },
    ])
    expect(await json(await owner.get(path(project) + '/connections'))).toMatchObject([
      { id: saved.id, enabled: true },
    ])
    expect((await request.get(path(copy) + '/app')).status()).toBe(401)
    auth.username = 'Bob'
    await request.get(base + '/auth/login')
    expect((await request.get(path(copy) + '/app')).status()).toBe(404)
    for (const action of ['undo', 'fork']) {
      expect((await request.post(path(copy) + '/' + action, { data: data(copy) })).status()).toBe(
        404,
      )
    }
    auth.username = 'Alice'

    // Suspending the source must not block or interrupt the copy.
    await open(copy, 'Updated', records)
    expect((await runtime(project, 'suspend')).state).toBe('suspended')
    await save('fork')
    const changed = await turn(
      copy,
      'Customize my copy',
      (input) => {
        expect(input).not.toContain(observation)
        return call('bash', {
          command: `set -e
test -z "$READINGS_TOKEN"
node node_modules/marker.js
echo '<h1>My copy</h1>' >index.html`,
        })
      },
      (input) => {
        expect(input).toContain('installed')
        return say('Customized.')
      },
    )
    expect(changed.last.app.version).toBe(2)
    const copyRecords = [...records, 'fork']
    await open(copy, 'My copy', copyRecords)
    await open(project, 'Updated', records)
    await save('source')
    expect(await app(project)).toEqual(undone.app)

    await page.goto('about:blank')
    await restart()
    await page.goto(base + '/auth/login')
    await open(copy, 'My copy', copyRecords)
    const sourceRecords = [...records, 'source']
    await open(project, 'Updated', sourceRecords)

    // The source retains the original session and ownership across restarts.
    await json(await owner.delete(base + '/api/connections/' + saved.id, { timeout: 90000 }))
    const followup = await turn(
      project,
      'Connect GitHub',
      (input) => {
        expect(input).toContain(observation)
        return call('bash', {
          command: `test -z "$READINGS_TOKEN" && printf '%s%s' connection- removed`,
        })
      },
      (input) => {
        expect(input).toContain('connection-removed')
        return call('request_connection', connection)
      },
      () => say('Please use the connection form.'),
    )
    expect(followup.events).toContainEqual({ connectionRequest: connection })
    expect(followup.events).not.toContainEqual({ refresh: true })
    expect(followup.last.app.version).toBe(4)
    const restored = await command(project, 'versions/1/restore')
    expect(restored.app.version).toBe(5)
    await open(project, 'Original', sourceRecords)
    await open(copy, 'My copy', copyRecords)
  } finally {
    await close()
  }
})

test('History reads loose and packed Git objects without waking or changing the VM', async ({
  page,
}) => {
  const { dir, base, owner, path, runtime, turn, restart, close } = await agentFixture(page)
  try {
    await restart()
    await page.goto(base + '/auth/login')
    const project: Project = await json(
      await owner.post(base + '/api/projects', {
        data: { title: 'Assets', description: '', starter: 'blank' },
      }),
    )
    await runtime(project, 'network-off')
    const { last } = await turn(
      project,
      'Save the binary fixture',
      () => call('bash', { command: "printf '\\000asm\\001\\000\\000\\000' > empty.wasm" }),
      () => say('Saved.'),
    )
    expect(last.app).toMatchObject({ version: 1, commit: expect.any(String), ready: false })
    await restart()
    await page.goto(base + '/auth/login')
    expect(await json(await owner.get(path(project) + '/versions'))).toMatchObject([
      { version: 1, commit: last.app.commit },
    ])
    const api = path(project)
    const snapshot = base + '/api/preview/' + project.id + '/'
    const read = async (file: string) => {
      const response = await owner.get(snapshot + file)
      expect(response.status(), file).toBe(200)
      return response.body()
    }
    const diff = (version: number) => owner.get(api + '/versions/' + version).then(json)
    const binary = Buffer.from([0, 97, 115, 109, 1, 0, 0, 0])
    expect(await read('empty.wasm')).toEqual(binary)
    expect((await diff(1)).files).toEqual(['empty.wasm'])

    await runtime(project, 'start')
    await page.goto(base + '/auth/app/' + project.id, { timeout: 120000 })
    const bytes = await page.evaluate(async () => {
      const response = await fetch('/empty.wasm')
      if (!response.ok) throw Error('Missing binary asset')
      return Array.from(new Uint8Array(await response.arrayBuffer()))
    })
    expect(bytes).toEqual([...binary])
    await page.goto('about:blank')

    await turn(
      project,
      'Add a script and a nested data file',
      () =>
        call('bash', {
          command: `set -e
mkdir -p nested
echo 'echo ready' > run.sh
python3 -c "for i in range(1000): print('Reading', i)" > nested/data.txt`,
        }),
      () => say('Added readings.'),
    )
    const { last: updated } = await turn(
      project,
      'Update one reading and make the script executable',
      () =>
        call('bash', {
          command: `set -e
sed -i 's/^Reading 500$/Revised 500/' nested/data.txt
chmod +x run.sh
printf '\\001' >> empty.wasm`,
        }),
      () => say('Changed one reading.'),
    )
    expect(updated.app.version).toBe(3)
    const file = Buffer.from(
      Array.from({ length: 1000 }, (_, i) => (i === 500 ? 'Revised ' : 'Reading ') + i + '\n').join(
        '',
      ),
    )
    const versions = await json(await owner.get(api + '/versions'))
    expect(versions.map((v: { version: number }) => v.version)).toEqual([3, 2, 1])
    for (const version of versions) expect(version).not.toHaveProperty('files')
    const changed = ['empty.wasm', 'nested/data.txt', 'run.sh']
    const running = await diff(3)
    expect(running.files).toEqual(changed)
    expect(running.diff).toContain('-Reading 500\n+Revised 500')
    expect(running.diff).toContain('100755')
    expect(running.diff).toContain('Binary files')
    const verify = async () => {
      expect(await read('nested/data.txt')).toEqual(file)
      expect(await read('empty.wasm')).toEqual(Buffer.concat([binary, Buffer.from([1])]))
      expect(await diff(3)).toEqual(running)
      expect((await owner.get(snapshot + 'missing.txt')).status()).toBe(404)
    }
    const disk = async () => {
      const root = join(dir, 'machines/c/smolvm/vms')
      const names = (await readdir(root, { withFileTypes: true })).filter(
        (entry) => entry.isDirectory() && !entry.name.startsWith('.'),
      )
      expect(names).toHaveLength(1)
      const { name } = names[0]
      const image = join(root, name, 'overlay.raw')
      const { ino, mtimeNs, size } = await stat(image, { bigint: true })
      return { image, ino, mtimeNs, size }
    }
    const idleRead = async (state: 'suspended' | 'stopped') => {
      const status = () => owner.get(api + '/runtime').then(json)
      expect((await status()).state).toBe(state)
      const before = await disk()
      expect(await json(await owner.get(api + '/versions'))).toEqual(versions)
      await verify()
      expect(await disk()).toEqual(before)
      expect((await status()).state).toBe(state)
    }

    await test.step('loose objects are readable while running, suspended and stopped', async () => {
      await verify()
      await runtime(project, 'suspend')
      await idleRead('suspended')
      // Race another History read with a browser visit that resumes the VM.
      const [result] = await Promise.all([
        diff(3),
        page.goto(base + '/auth/app/' + project.id, { timeout: 120000 }),
      ])
      expect(result.files).toEqual(changed)
      await page.goto('about:blank')
      await runtime(project, 'stop')
      await idleRead('stopped')
    })

    await test.step('a Git delta survives packing, suspension and a host restart', async () => {
      const packed = await turn(
        project,
        'Pack the repository without editing the source',
        () =>
          call('bash', {
            command: `set -e
git gc --aggressive --prune=now
python3 - <<'PY'
import subprocess
from pathlib import Path
def git(*args):
    return subprocess.check_output(['git', *args], text=True).strip()
blobs = {git('rev-parse', rev + ':nested/data.txt') for rev in ['HEAD', 'HEAD^']}
assert len(blobs) == 2
delta = False
for idx in Path('.git/objects/pack').glob('*.idx'):
    for line in git('verify-pack', '-v', str(idx)).splitlines():
        fields = line.split()
        if len(fields) == 7 and fields[0] in blobs and fields[6] in blobs:
            delta = True
assert delta
assert git('diff', '--name-only', 'HEAD^', 'HEAD').splitlines() == ['empty.wasm', 'nested/data.txt', 'run.sh']
print('verified-' + 'packed-readings')
PY`,
          }),
        (input) => {
          expect(input).toContain('verified-packed-readings')
          return say('Packed.')
        },
      )
      expect(packed.last.app).toMatchObject({ version: 3, commit: updated.app.commit })
      await verify()
      await runtime(project, 'suspend')
      await idleRead('suspended')
      await restart()
      await page.goto(base + '/auth/login')
      await idleRead('suspended')
      await runtime(project, 'stop')
      await idleRead('stopped')
    })

    await test.step('a missing disk leaves History intact and stops startup', async () => {
      const original = await disk()
      const offline = join(dir, 'offline-draft.raw')
      await rename(original.image, offline)
      try {
        expect((await owner.get(api + '/versions/3')).status()).toBe(503)
        const start = await owner.post(api + '/runtime', {
          data: { action: 'start' },
          timeout: 120000,
        })
        expect(start.status()).toBe(503)
        await expect(stat(original.image)).rejects.toMatchObject({ code: 'ENOENT' })
        expect(await json(await owner.get(api + '/versions'))).toEqual(versions)
      } finally {
        await rename(offline, original.image)
      }
      expect(await disk()).toEqual(original)
      await idleRead('stopped')
    })
  } finally {
    await close()
  }
})
