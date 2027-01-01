import { expect, test } from '@playwright/test'
import { agentFixture, call, json, say, type Project } from './agent-fixture'

// Use Debian's SQLite library directly so Cargo can build without crates.io.
const server = String.raw`use std::{fs, io::{Read, Write}, net::TcpListener, ptr};

#[link(name = "sqlite3")]
extern "C" {
    fn sqlite3_open(path: *const u8, db: *mut *mut u8) -> i32;
    fn sqlite3_exec(db: *mut u8, sql: *const u8, callback: *mut u8, arg: *mut u8, err: *mut u8) -> i32;
    fn sqlite3_last_insert_rowid(db: *mut u8) -> i64;
}

fn main() {
    let mut db = ptr::null_mut();
    unsafe { assert_eq!(sqlite3_open(b"/data/visits.db\0".as_ptr(), &mut db), 0); }
    let title = fs::read_to_string("dist/nested/title").unwrap();
    let version = include_str!("../version");
    for mut stream in TcpListener::bind("0.0.0.0:8080").unwrap().incoming().flatten() {
        let mut buf = [0; 1024];
        if stream.read(&mut buf).unwrap_or(0) == 0 { continue; }
        let number = unsafe {
            if buf.starts_with(b"GET /visit ") {
                let sql = b"CREATE TABLE IF NOT EXISTS visits (id INTEGER PRIMARY KEY); INSERT INTO visits DEFAULT VALUES;\0";
                assert_eq!(sqlite3_exec(db, sql.as_ptr(), ptr::null_mut(), ptr::null_mut(), ptr::null_mut()), 0);
            }
            sqlite3_last_insert_rowid(db)
        };
        let body = format!("{title} {version} {number}");
        let _ = write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{}", body.len(), body);
    }
}`

const create = `set -eu
mkdir -p src
cat > Cargo.toml <<'TOML'
[package]
name="counter"
version="0.1.0"
edition="2021"
[profile.release]
strip=true
TOML
cat > src/main.rs <<'RS'
${server}
RS
cat > build.sh <<'SH'
set -eu
test "$(id -u)" = 1000
cargo build --release --offline
mkdir -p dist/nested
printf "Visits" > dist/nested/title
SH
echo '{"build":"sh build.sh","artifacts":["target/release/counter","dist/"],"start":"./target/release/counter"}' > lumi.json
printf one > version
sh build.sh
test -x target/release/counter && printf 'built-%s' counter`

test('publish, update and undo a Rust app with a persistent SQLite database', async ({ page }) => {
  test.skip(process.env.LUMI_APT_TEST !== '1', 'Uses the public Debian repositories')
  const { base, auth, owner, command, turn, restart, close } = await agentFixture(page)
  try {
    Object.assign(auth.env, { LUMI_AGENT_PRIVILEGES: 'extended' })
    await restart()
    await page.goto(base + '/auth/login')
    const p: Project = await json(
      await owner.post(base + '/api/projects', {
        data: { title: 'Rust visits', description: '', starter: 'blank' },
      }),
    )
    async function visit(id: string, expected: string) {
      await page.goto(base + '/auth/app/' + id, { timeout: 120000 })
      expect(await page.evaluate(async () => (await fetch('/visit')).text())).toBe(expected)
    }
    const { last } = await turn(
      p,
      'Build a Rust visitor counter using SQLite.',
      () => call('install_packages', { packages: ['cargo', 'rustc', 'libsqlite3-dev'] }),
      (input) => {
        expect(input).toContain('Packages installed in the draft.')
        return call('bash', { command: create, timeout: 90 })
      },
      (input) => {
        expect(input).toContain('built-counter')
        return say('Built a Rust app.')
      },
    )
    expect(last.warning).toBeFalsy()
    await visit(p.id, 'Visits one 1')
    const first = await command(p, 'publish')
    await visit(first.id, 'Visits one 1')
    await turn(
      p,
      'Update the counter.',
      () => call('bash', { command: 'printf two > version && sh build.sh' }),
      () => say('Updated.'),
    )
    expect(await command(p, 'publish')).toMatchObject({ id: first.id, version: 2 })
    await visit(first.id, 'Visits two 2')
    const undone = await command(p, 'undo')
    p.revision = undone.project.revision
    await visit(p.id, 'Visits one 2')
    expect(await command(p, 'publish')).toMatchObject({ id: first.id, version: 3 })
    await visit(first.id, 'Visits one 3')
    await turn(
      p,
      'Simulate a failed build.',
      () => call('write', { path: 'build.sh', content: 'exit 1' }),
      () => say('Ready for the failure check.'),
    )
    const failed = await owner.post(base + '/api/projects/' + p.id + '/publish', {
      data: { revision: p.revision },
    })
    expect(failed.status()).toBe(409)
    expect(await failed.text()).toContain('lumi-build.log')
    await visit(first.id, 'Visits one 4')
  } finally {
    await close()
  }
})
