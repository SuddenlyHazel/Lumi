import { expect, test } from '@playwright/test'
import { agentFixture, call, json, say, type Project } from './agent-fixture'

const unprivileged = `set -eu
test "$(id -u)" = 1000
test ! -w /usr/bin
grep -Eq '^NoNewPrivs:[[:space:]]+1$' /proc/self/status`

const compile = `${unprivileged}
cc -x c - -llua5.4 -o /tmp/check-lua <<'END'
#include <lua5.4/lua.h>
#include <stdio.h>
int main(void) { printf("Linked with Lua %.0f", lua_version(NULL)); }
END
/tmp/check-lua
echo '<h1>Lua</h1>' > index.html
cat > serve.sh <<'END'
${unprivileged}
exec python3 -m http.server 8080
END
echo '{"install":"! command -v lua5.4","start":"sh serve.sh"}' >lumi.json`

test('only an online extended draft can install system packages', async ({ page }) => {
  test.skip(process.env.LUMI_APT_TEST !== '1', 'Uses the public Debian repositories')
  const { base, auth, owner, command, runtime, turn, restart, close } = await agentFixture(page)
  try {
    Object.assign(auth.env, { LUMI_AGENT_PRIVILEGES: 'extended' })
    await restart()
    await page.goto(base + '/auth/login')
    const p: Project = await json(
      await owner.post(base + '/api/projects', {
        data: { title: 'Lua', description: '', starter: 'blank' },
      }),
    )
    const { last } = await turn(
      p,
      'Add Lua to my draft.',
      // APT could interpret this typo as a regular expression matching liblua5.4-dev.
      () => call('install_packages', { packages: ['liblua5.4.dev'] }),
      (input) => {
        expect(input).toContain('Package unavailable. Check the exact Debian package names.')
        return call('install_packages', { packages: ['lua5.4', 'liblua5.4-dev'] })
      },
      (input) => {
        expect(input).toContain('Packages installed in the draft.')
        return call('bash', { command: compile })
      },
      (input) => {
        expect(input).toContain('Linked with Lua 504')
        return say('Lua works.')
      },
    )
    expect(last.warning).toBeFalsy()
    // The publish install hook requires a clean VM. Both servers check their privileges.
    await command(p, 'publish')

    async function checkDisabled() {
      await turn(
        p,
        'Check Lua.',
        (input) => {
          expect(input).toContain('System package installation is disabled')
          return call('bash', { command: unprivileged + '\nlua5.4 -v' })
        },
        (input) => {
          expect(input).toContain('Lua 5.4.')
          return say('Still installed.')
        },
      )
    }
    await runtime(p, 'network-off')
    await checkDisabled()
    await runtime(p, 'network-on')
    Object.assign(auth.env, { LUMI_AGENT_PRIVILEGES: 'standard' })
    await restart()
    await page.goto(base + '/auth/login')
    await checkDisabled()
  } finally {
    await close()
  }
})
