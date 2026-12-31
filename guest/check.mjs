// The same offline smoke test runs in the build image and the exported VM.
import { strict as assert } from 'node:assert'
import { execFileSync } from 'node:child_process'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { chromium } from 'playwright'
import { createAgentSession, SessionManager } from '@earendil-works/pi-coding-agent'

assert.equal(typeof createAgentSession, 'function')
assert.equal(SessionManager.inMemory().getEntries().length, 0)

assert.equal(process.getuid(), 1000)
assert.equal(process.cwd(), '/workspace')
for (const program of ['node', 'npm', 'python', 'pip', 'git', 'rg', 'curl', 'cc', 'make']) {
  console.log(execFileSync(program, ['--version'], { encoding: 'utf8' }).split('\n')[0])
}
execFileSync('unzip', ['-v'])
const cwd = mkdtempSync('/workspace/.lumi-smoke-')
try {
  const run = (program, ...args) => execFileSync(program, args, { cwd, encoding: 'utf8' })
  run('git', 'init', '-q')
  writeFileSync(join(cwd, 'hello.txt'), 'Hello, Lumi!')
  run('git', 'add', 'hello.txt')
  run('git', 'commit', '-qm', 'Initial version')
  assert.equal(run('git', 'show', 'HEAD:hello.txt'), 'Hello, Lumi!')
  assert.equal(
    run(
      'python',
      '-c',
      'import sqlite3; print(sqlite3.connect(":memory:").execute("select 42").fetchone()[0])',
    ).trim(),
    '42',
  )
  run('node', '-e', 'require("playwright")')
  run('node', '--input-type=module', '-e', 'import "playwright"')
  console.log('Git, SQLite and project module resolution passed')
} finally {
  rmSync(cwd, { recursive: true })
}

const browser = await chromium.launch()
try {
  const page = await browser.newPage()
  await page.setContent('<button onclick="this.textContent=\'Clicked\'">Ready</button>')
  await page.getByRole('button', { name: 'Ready' }).click()
  assert.equal(await page.locator('button').innerText(), 'Clicked')
  assert((await page.screenshot()).length > 0)
  console.log('Chromium interaction and screenshot passed')
} finally {
  await browser.close()
}
