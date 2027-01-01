"""Project server and process controller, run inside the project's Linux VM."""
from contextlib import closing
import fcntl
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import mimetypes
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import time
from urllib.parse import unquote, urlsplit
import uuid

ROOT = Path("/workspace")
DATA = Path("/data")
HERE = Path(__file__).resolve().parent
CONTROL = Path("/tmp/lumi-server")
PORT = 8080

# No project ID or bearer token crosses the application boundary. Only the
# selected VM's database is available at this origin. File names are opaque keys.
SDK = b"""
(() => {
  async function request(kind, name, method = 'GET', body, version) {
    const headers = {};
    if (name !== undefined && (!name || typeof name !== 'string')) throw Error('Use a nonempty key.');
    if (body !== undefined && kind === 'storage') headers['Content-Type'] = 'application/json';
    if (version === null) headers['If-None-Match'] = '*';
    else if (version !== undefined) headers['If-Match'] = version;
    const path = '/lumi/' + kind + (name === undefined ? '' : '?key=' + encodeURIComponent(name));
    const response = await fetch(path, {method, headers, body, mode:'same-origin'});
    if (response.status === 412) throw Error('Changed in another window. Reload to see the latest version.');
    if (!response.ok) throw Error('Could not access app data (' + response.status + ').');
    return response;
  }
  const storage = {
    async read(key) {
      const res = await request('storage', key);
      return {value: await res.json(), version:res.headers.get('ETag')};
    },
    async get(key) { return (await storage.read(key)).value; },
    async set(key, value, version) {
      const data = JSON.stringify(value);
      if (data === undefined) throw Error('Use a JSON value.');
      return (await request('storage', key, 'PUT', data, version)).headers.get('ETag');
    },
    async delete(key, version) { await request('storage', key, 'DELETE', undefined, version); },
    async keys() { return (await request('storage')).json(); }
  };
  const files = {
    async get(name) { return (await request('files', name)).blob(); },
    async put(name, data) { await request('files', name, 'PUT', data); },
    async delete(name) { await request('files', name, 'DELETE'); },
    async list() { return (await request('files')).json(); }
  };
  const auth = {
    async me() { return (await request('auth/me')).json(); }
  };
  window.lumi = {...window.lumi, auth, storage, files};
})();
"""

# Only public web assets are served. Private files, dependencies, configuration
# and application data are never available as a directory tree over HTTP.
PUBLIC = frozenset("""
    .html .htm .js .mjs .css .json .wasm .xml .webmanifest .md .txt .csv
    .ico .png .gif .webp .avif .svg .jpg .jpeg .woff .woff2 .ttf .otf .eot
    .pdf .webm .mp4 .m4v .ogg .mp3 .wav .opus .flac .vtt .glb .gltf
""".split())
PRIVATE = {"node_modules", "__pycache__", "lumi.json", "package.json", "package-lock.json",
           "tsconfig.json", "composer.json", "jsconfig.json", "credentials.json", "secrets.json"}


def asset(path):
    if path in ("/lumi/carbon.js", "/lumi/echarts.js"):
        return HERE / Path(path).name
    parts = (path + "index.html" if path.endswith("/") else path).split("/")[1:]
    if any(not part or part.startswith(".") or part in PRIVATE for part in parts):
        return None
    file = ROOT.joinpath(*parts)
    if file.suffix.lower() not in PUBLIC or file.resolve() != file or not file.is_file():
        return None
    return file


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        # No access log. URLs can include app data.
        pass

    def headers_for(self, status, mime, size, version=None):
        self.send_response(status)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(size))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Cross-Origin-Resource-Policy", "same-origin")
        if version:
            self.send_header("ETag", version)
        self.end_headers()

    def reply(self, body=b"", mime="application/json", status=200, version=None):
        self.headers_for(status, mime, len(body), version)
        if body and self.command != "HEAD":
            self.wfile.write(body)

    def handle_app(self):
        try:
            parsed = urlsplit(self.path)
            if not parsed.path.startswith("/") or parsed.netloc:
                return self.send_error(400)
            path = unquote(parsed.path, errors="strict")
            if path in ("/lumi/storage", "/lumi/files"):
                return self.storage(path[6:], parsed.query)
            if self.command not in ("GET", "HEAD"):
                return self.send_error(405)
            if path == "/lumi/runtime.js":
                return self.reply(SDK, "text/javascript")
            file = asset(path)
            if file is None:
                return self.send_error(404)
            with file.open("rb") as source:
                mime = mimetypes.guess_type(file.name)[0] or "application/octet-stream"
                self.headers_for(200, mime, os.fstat(source.fileno()).st_size)
                if self.command != "HEAD":
                    shutil.copyfileobj(source, self.wfile)
        except (ValueError, UnicodeError):
            self.send_error(400)
        except (FileNotFoundError, NotADirectoryError):
            self.send_error(404)
        except (BrokenPipeError, ConnectionResetError):
            pass
        except (OSError, sqlite3.Error) as error:
            print(f"Request error: {error}", file=sys.stderr)
            self.send_error(500)

    do_GET = do_HEAD = do_PUT = do_DELETE = handle_app

    def storage(self, kind, query):
        origin = self.headers.get("Origin")
        scheme = self.headers.get("X-Forwarded-Proto", "http")
        if (scheme not in ("http", "https")
                or (origin and origin != scheme + "://" + self.headers.get("Host", ""))
                or self.headers.get("Sec-Fetch-Site", "same-origin") not in ("same-origin", "none")):
            return self.send_error(403)
        test = self.headers.get("X-Lumi-Test")
        if test is not None:
            if not re.fullmatch(r"[A-Za-z0-9_-]{1,80}", test):
                return self.send_error(400)
            path = Path("/tmp/lumi-browser") / (test + ".sqlite3")
            path.parent.mkdir(mode=0o700, exist_ok=True)
        else:
            path = DATA / "lumi-store.sqlite3"
        key = unquote(query[4:], errors="strict") if query.startswith("key=") else None
        read = self.command in ("GET", "HEAD")
        if (query or not read) and not key:
            return self.send_error(400)
        if self.command == "PUT":
            length = int(self.headers.get("Content-Length", "-1"))
            if length < 0:
                return self.send_error(411)
            value = self.rfile.read(length)
            if len(value) != length:
                return self.send_error(400)
            if kind == "storage":
                json.loads(value.decode("utf-8"))
        with closing(sqlite3.connect(path)) as db:
            db.execute("""CREATE TABLE IF NOT EXISTS records (
                kind TEXT NOT NULL, name TEXT NOT NULL, value BLOB NOT NULL, version TEXT NOT NULL,
                PRIMARY KEY(kind, name))""")
            if key is None:
                keys = db.execute("SELECT name FROM records WHERE kind=? ORDER BY name", (kind,))
                return self.reply(json.dumps([name for name, in keys]).encode())
            args = (kind, key)
            if read:
                row = db.execute("SELECT value,version FROM records WHERE kind=? AND name=?", args).fetchone()
                if not row:
                    return self.reply(b"null") if kind == "storage" else self.send_error(404)
                mime = "application/json" if kind == "storage" else "application/octet-stream"
                return self.reply(row[0], mime, version=row[1])
            db.execute("BEGIN IMMEDIATE")
            row = db.execute("SELECT version FROM records WHERE kind=? AND name=?", args).fetchone()
            if ((self.headers.get("If-None-Match") == "*" and row) or
                    ("If-Match" in self.headers and (not row or row[0] != self.headers["If-Match"]))):
                db.rollback()
                return self.send_error(412)
            version = None
            if self.command == "DELETE":
                db.execute("DELETE FROM records WHERE kind=? AND name=?", args)
            else:
                version = f'"{uuid.uuid4().hex}"'
                db.execute("INSERT OR REPLACE INTO records VALUES(?,?,?,?)", (*args, value, version))
            db.commit()
            return self.reply(status=204, version=version)


def configuration():
    path = ROOT / "lumi.json"
    config = json.loads(path.read_text()) if path.is_file() else {}
    if not isinstance(config, dict):
        raise ValueError("lumi.json must be an object")
    start = config.get("start")
    jobs = config.get("jobs", [])
    if start is not None and (not isinstance(start, str) or not start.strip()):
        raise ValueError("lumi.json start must be a nonempty command")
    if not isinstance(jobs, list) or not all(isinstance(j, str) and j.strip() for j in jobs):
        raise ValueError("lumi.json jobs must be an array of commands")
    return config


def signature(config):
    """Refresh a changed backend, leaving hot reload and static assets alone."""
    digest = hashlib.sha256(json.dumps(config, sort_keys=True).encode())
    if config.get("jobs") or (config.get("start") and not config.get("hmr")):
        files = subprocess.run(["git", "ls-files", "-co", "--exclude-standard", "-z"],
                               capture_output=True, cwd=ROOT)
        for name in sorted(set(files.stdout.split(b"\0")) - {b""}):
            file = ROOT / os.fsdecode(name)
            if file.is_file() and not file.is_symlink():
                digest.update(name + b"\0")
                with file.open("rb") as source:
                    digest.update(hashlib.file_digest(source, "sha256").digest())
    return digest.hexdigest()


def serve(config):
    """One process group contains this supervisor, the app and its jobs."""
    env = dict(os.environ, PORT=str(PORT), HOST="0.0.0.0", LUMI_DATA_DIR=str(DATA))
    children = []
    static = None

    def launch(command):
        return subprocess.Popen(command, cwd=ROOT, shell=True, env=env, stdin=subprocess.DEVNULL)

    def terminate(*_):
        raise SystemExit(0)

    signal.signal(signal.SIGTERM, terminate)
    try:
        if config.get("start"):
            backend = launch(config["start"])
            children.append(backend)
        else:
            backend = None
            static = ThreadingHTTPServer(("0.0.0.0", PORT), Handler)
            static.timeout = 0.5
        for job in config.get("jobs", []):
            children.append(launch(job))
        while True:
            for child in children.copy():
                if child.poll() is not None:
                    children.remove(child)
                    if child is backend:
                        raise RuntimeError(f"App server exited ({child.returncode})")
                    print(f"Background process {child.pid} exited ({child.returncode})", flush=True)
            if static:
                static.handle_request()
            else:
                time.sleep(0.3)
    finally:
        if static:
            static.server_close()
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        os.killpg(os.getpid(), signal.SIGTERM)
        for child in children:
            try:
                child.wait(timeout=1)
            except subprocess.TimeoutExpired:
                child.kill()


def identity(pid):
    # A guest restart may recycle the PID stored by the last boot.
    try:
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        if fields[0] != "Z" and int(fields[2]) == pid:
            return Path("/proc/sys/kernel/random/boot_id").read_text().strip() + ":" + fields[19]
    except FileNotFoundError:
        pass
    return None


def ready():
    try:
        with socket.create_connection(("127.0.0.1", PORT), timeout=0.35):
            return True
    except OSError:
        return False


def stop(pid):
    try:
        os.killpg(pid, signal.SIGTERM)
        for _ in range(50):
            # A job can remain after the supervisor and listener exit.
            # ProcessLookupError means the entire group is gone.
            os.killpg(pid, 0)
            time.sleep(0.05)
        os.killpg(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def control(action):
    state_file = CONTROL / "state.json"
    state = json.loads(state_file.read_text()) if state_file.exists() else {}
    pid = state.get("pid")
    if pid and identity(pid) != state["identity"]:
        pid = None
    healthy = bool(pid and ready())
    if action == "status":
        print("running" if healthy else "stopped")
        return 0 if healthy else 1

    if action == "stop":
        if pid:
            stop(pid)
        state_file.unlink(missing_ok=True)
        return 0

    config = configuration()
    digest = signature(config)
    if healthy and action in ("start", "refresh") and digest == state["signature"]:
        return 0
    if pid:
        stop(pid)
        state_file.unlink(missing_ok=True)
    if ready():
        raise RuntimeError(f"Another app is listening on port {PORT}")

    log = DATA / "lumi-server.log"
    if log.exists() and log.stat().st_size > 1024 * 1024:
        log.replace(log.with_suffix(".old.log"))
    with log.open("ab") as output:
        proc = subprocess.Popen([sys.executable, "-I", "-u", __file__, "run"],
                                cwd=ROOT, start_new_session=True, stdin=subprocess.DEVNULL,
                                stdout=output, stderr=subprocess.STDOUT)
    tmp = state_file.with_suffix(".tmp")
    tmp.write_text(json.dumps({"pid": proc.pid, "identity": identity(proc.pid), "signature": digest}))
    tmp.replace(state_file)
    for _ in range(200):
        if proc.poll() is not None:
            break
        if ready():
            return 0
        time.sleep(0.1)
    if proc.poll() is None:
        stop(proc.pid)
    state_file.unlink(missing_ok=True)
    raise RuntimeError(f"App did not start on port {PORT}. See {log}.")


def main(action):
    if action == "run":
        if os.getpgrp() != os.getpid():
            os.setpgid(0, 0)
        serve(configuration())
    elif action in ("start", "status", "stop", "restart", "refresh"):
        CONTROL.mkdir(mode=0o700, exist_ok=True)
        with (CONTROL / "lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            return control(action)
    else:
        raise ValueError("Usage: serve.py start|status|stop|restart|refresh|run")


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1] if len(sys.argv) == 2 else ""))
    except (OSError, RuntimeError, ValueError) as error:
        sys.exit(str(error))
