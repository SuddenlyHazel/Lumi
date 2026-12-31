r"""Exercise Lumi's credential handoff against a local TLS server in a private network.

After the regular Linux debug build, run the following from Lumi/. The fixture
needs a private loopback address and must listen on HTTPS port 443. The guest
and workers run without the capabilities used to set up the test server.

sudo systemd-run --quiet --wait --pipe --collect --working-directory="$PWD" \
    --uid="$(id -un)" --gid="$(id -gn)" -p SupplementaryGroups=kvm \
    -p PrivateNetwork=yes -p 'AmbientCapabilities=CAP_NET_ADMIN CAP_NET_BIND_SERVICE' \
    -p TemporaryFileSystem=/tmp:mode=1777,size=12G -p UMask=0077 -p MemorySwapMax=0 \
    /usr/bin/python3 tests/connection_vm.py target/debug/lumi
"""

import http.server
import json
import os
from pathlib import Path
import secrets
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import urllib.request

# A regular backend sees just a placeholder. Exercise its normal HTTPS client
# and return what the upstream echoed, to test SmolVM's response scrubbing.
APP = """
import http.server, os, socket, urllib.error, urllib.request
resolve = socket.getaddrinfo
socket.getaddrinfo = lambda host, *args: resolve("192.0.2.1" if host == "service.test" else host, *args)
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        token = os.getenv(self.path[1:])
        if not token:
            status, body = 200, b'disconnected'
        elif not token.startswith('SMOL_PLACEHOLDER_'):
            status, body = 500, b'unexpected value in guest'
        else:
            request = urllib.request.Request('https://service.test/',
                headers={'Authorization': 'Bearer ' + token})
            try:
                with urllib.request.urlopen(request, timeout=10) as response:
                    status, body = response.status, response.read()
            except urllib.error.HTTPError as e:
                status, body = 200, str(e.code).encode()
            except Exception as e:
                status, body = 200, str(e).encode()
        self.send_response(status)
        self.end_headers()
        self.wfile.write(body)
http.server.HTTPServer(('0.0.0.0', 8080), Handler).serve_forever()
"""


class Upstream(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        valid = self.headers.get("Authorization") == "Bearer " + self.server.token
        body = b"authenticated " + self.server.token.encode() if valid else b"invalid"
        self.send_response(200 if valid else 401)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def upstream():
    subprocess.run(["/usr/sbin/ip", "addr", "add", "192.0.2.1/32", "dev", "lo"], check=True)

    def openssl(*args):
        subprocess.run(["openssl", *args], check=True, stderr=subprocess.DEVNULL)

    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=Test",
            "-days", "1", "-keyout", "ca.key", "-out", "ca.pem")
    openssl("req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=service.test",
            "-addext", "subjectAltName=DNS:service.test", "-keyout", "key", "-out", "csr")
    openssl("x509", "-req", "-in", "csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-days", "1", "-copy_extensions", "copy", "-out", "leaf.pem")
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain("leaf.pem", "key")
    server = http.server.ThreadingHTTPServer(("192.0.2.1", 443), Upstream)
    server.socket = context.wrap_socket(server.socket, server_side=True)
    server.token = secrets.token_hex(32)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def check(binary, target, root):
    os.chdir(root)
    release = "smolvm-1.46.5-linux-x86_64"
    # Set the XDG paths directly. The upstream CLI rewrites them when
    # SMOLVM_DATA_DIR is set, which would create a separate machine database.
    env = {
        "HOME": root,
        "PATH": "/usr/bin:/bin",
        "XDG_DATA_HOME": root / "d",
        "XDG_CACHE_HOME": root / "c",
        "SMOLVM_LIB_DIR": root / "lib",
        "SMOLVM_AGENT_ROOTFS": root / "agent-rootfs",
    }

    def run(*args, data=None):
        return subprocess.run(
            ["setpriv", "--ambient-caps=-all", "--inh-caps=-all", "--", *args],
            env=env, check=True, timeout=120, stdout=subprocess.PIPE,
            input=json.dumps(data).encode() if data else b"",
        ).stdout

    run("tar", "xzpf", target / (release + ".tgz"))
    run("tar", "xzpf", target / "downloads" / (release + ".tar.gz"),
        "--strip-components=1", release + "/smolvm-bin")
    debian = root / "agent-rootfs/opt/debian"
    debian.mkdir(parents=True, exist_ok=True)
    run("tar", "xpf", target / "lumi-tools.tar.zst", "-C", debian)
    project = "cksu72iptg32dfqv5rakto3krqrap2pib33an44bq67a7lr6k73q"
    # Seed only this fixture's private root image. The sync operation expects
    # a Git commit from an existing project and no longer takes a file map.
    for name, contents in {"lumi.json": '{"start":"exec python3 app.py"}', "app.py": APP}.items():
        path = debian / "workspace" / name
        path.write_text(contents)
        path.chmod(0o644)
    server = upstream()
    # Precreate a test-only machine with permission to reach the local
    # server and trust its CA. Lumi itself never needs the upstream CLI.
    run("./smolvm-bin", "machine", "create", "--name", "lumi-" + project, "--net",
        "--net-backend", "virtio-net", "--mem", "2048", "--cpus", "2", "--no-workspace",
        "--storage", "2", "--overlay", "2", "--extra-ca-roots", "ca.pem")

    # Explicit sizes select raw disks. Start once to allocate them before
    # asking Lumi to open an existing machine.
    run("./smolvm-bin", "machine", "start", "--branchable", "--name", "lumi-" + project)
    run("./smolvm-bin", "machine", "stop", "--name", "lumi-" + project)

    def worker(action, data=None):
        return run(binary, "_machine", project, action, data=data)

    def start(enabled=True, online=True):
        bindings = [
            {"name": "TEST_TOKEN", "host": "service.test", "secret": server.token},
            {"name": "OTHER_KEY", "host": "other.test", "secret": secrets.token_hex(32)},
        ] if enabled else []
        boot = worker("boot" if online else "offline", {"bindings": bindings, "create": False})
        port = json.loads(boot)["port"]
        worker("serve")

        def fetch(key):
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/{key}", timeout=20) as response:
                return response.read()

        body = fetch("TEST_TOKEN")
        if enabled and online:
            assert server.token.encode() not in body, "secret leaked in echo"
            assert body.startswith(b"authenticated "), body
            assert fetch("OTHER_KEY") in (b"403", b"405")
        else:
            assert body == b"disconnected"

    try:
        start()
        worker("pause")
        server.token = secrets.token_hex(32)
        start()
        worker("stop")
        start(online=False)
        worker("stop")
        start()
        worker("stop")
        start(False)
        print("Verified HTTPS substitution, response scrubbing, host scoping, resume, rotation, offline mode and removal.")
    finally:
        worker("stop")
        server.shutdown()


if __name__ == "__main__":
    if [name for _, name in socket.if_nameindex()] != ["lo"]:
        sys.exit("Run in a private network namespace as described in the test.")
    with tempfile.TemporaryDirectory(prefix="cv-") as folder:
        check(Path(sys.argv[1]).resolve(), Path("target").resolve(), Path(folder))
