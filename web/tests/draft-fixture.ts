import { expect, type APIRequestContext } from '@playwright/test'
import { resolve } from 'node:path'
import { call, json, responses, say, scriptedTurns, startHost, type Project } from './agent-fixture'
import { binary } from './workspace'

type Draft = { title: string; versions: Record<string, string>[] }

// Let the normal Pi save protocol create Git commits and accept their IDs.
// Even release tests can prepare their disposable disks with a debug binary,
// the only build that supports a loopback Responses server.
export async function seedDrafts(dir: string, request: APIRequestContext, drafts: Draft[]) {
  const executable = binary.includes('/debug/')
    ? binary
    : resolve(process.env.LUMI_SEED_BIN ?? '../target/debug/lumi')
  const model = await responses()
  try {
    const { base, shutdown } = await startHost(dir, { model: model.url, executable })
    try {
      const turn = scriptedTurns(request, base, model)
      const ids: string[] = []
      for (const { title, versions } of drafts) {
        const project: Project = await json(
          await request.post(base + '/api/projects', {
            data: { title, description: '', starter: 'blank' },
          }),
        )
        ids.push(project.id)
        const runtime = (action: string) =>
          request
            .post(base + '/api/projects/' + project.id + '/runtime', {
              data: { action },
              timeout: 120000,
            })
            .then(json)
        await runtime('network-off')
        for (const [index, files] of versions.entries()) {
          const command = `node --input-type=module <<'JS'
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname } from 'node:path'
for (const [name, content] of Object.entries(${JSON.stringify(files)})) {
  mkdirSync(dirname(name), { recursive: true })
  writeFileSync(name, content)
}
JS`
          const result = await turn(
            project,
            'Prepare version ' + (index + 1),
            () => call('bash', { command }),
            () => say(index === versions.length - 1 ? 'Saved conversation' : 'First version'),
          )
          expect(result.last.app).toMatchObject({
            version: index + 1,
            commit: expect.stringMatching(/^[a-f0-9]{40}$/),
          })
        }
        await runtime('stop')
      }
      return ids
    } finally {
      await shutdown()
    }
  } finally {
    model.close()
  }
}
