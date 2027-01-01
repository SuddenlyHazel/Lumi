"""Transfer a saved tree once, then serve it from the publication's Git disk."""
import base64
from contextlib import closing, suppress
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import tempfile
import uuid

import artifacts
import project
import serve
import supervision

OUTPUT_LIMIT = 64 * 1024
TRUNCATED = b"[truncated]\n"


def _position(path):
    try:
        info = path.lstat()
        return info.st_ino, info.st_size
    except OSError:
        return None, 0


def _bounded(text, *, partial=False, clipped=False):
    # If clipping removed "password=" or a PEM header, the host redactor
    # cannot identify the remainder. Drop an incomplete line and any orphaned
    # key material. Leave complete lines for the host's ordinary redaction.
    data = text.encode("utf-8", "replace")
    clipped = clipped or partial or len(data) > OUTPUT_LIMIT
    if clipped:
        budget = OUTPUT_LIMIT - len(TRUNCATED)
        if len(data) > budget:
            partial = data[-budget - 1] != ord("\n")
            data = data[-budget:]
        if partial:
            data = data.partition(b"\n")[2]
    pos = skip = 0
    for line in data.splitlines(keepends=True):
        if b"-----BEGIN " in line and b"PRIVATE KEY-----" in line:
            break
        if clipped and pos == skip and re.fullmatch(rb"[a-zA-Z0-9+/=]{48,}", line.rstrip()):
            skip += len(line)
        pos += len(line)
        if b"-----END " in line and b"PRIVATE KEY-----" in line:
            skip = pos
            break
    prefix = TRUNCATED if clipped or skip else b""
    return (prefix + data[skip:]).decode("utf-8", "ignore")


def _tail(path, position):
    """Read only this stage's output, even if serve rotated a large old log."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as stream:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode):
                return ""
            inode, start = position
            if info.st_ino != inode or info.st_size < start:
                start = 0
            if info.st_size == start:
                return ""
            offset = max(start, info.st_size - OUTPUT_LIMIT)
            stream.seek(max(0, offset - 1))
            partial = offset > 0 and stream.read(1) != b"\n"
            text = stream.read(OUTPUT_LIMIT).decode("utf-8", "replace")
            return _bounded(text, partial=partial, clipped=offset > start)
    except OSError:
        return ""


class Progress:
    """Emit opt-in JSON events. Free-form diagnostics belong only in output."""
    def __init__(self, enabled):
        self.enabled = enabled
        self.name = None

    def begin(self, name):
        if not self.enabled:
            return
        self.finish()
        self.name = name
        self.log = project.DATA / ("lumi-build.log" if name in ("build", "package")
                                   else "lumi-server.log")
        self.position = _position(self.log)
        print(json.dumps({"stage": name, "status": "running"}), flush=True)

    def finish(self, error=None):
        if not self.name:
            return
        event = {"stage": self.name, "status": "failed" if error else "succeeded"}
        output = _tail(self.log, self.position)
        if error:
            if isinstance(error, project.MissingSource):
                reason = "source_missing"
            elif isinstance(error, (subprocess.TimeoutExpired, TimeoutError)):
                reason = "timeout"
            elif isinstance(error, supervision.FailedJob):
                reason = "job_failed"
            elif self.name == "package" and isinstance(error, FileNotFoundError):
                reason = "missing_artifact"
            elif self.name == "services":
                reason = "service_unavailable"
            elif self.name == "build" and type(error) is ValueError:
                reason = "invalid_manifest"
            else:
                reason = self.name + "_failed"
            event["reason"] = reason
            if (code := getattr(error, "returncode", None)) is not None:
                event["exitCode"] = code
            # Avoid command lines, tracebacks and any unbounded exception data.
            if isinstance(error, (ValueError, OSError, RuntimeError)) and str(error) not in output:
                output = f"{output.rstrip()}\n{error}".lstrip("\n")
        if output:
            event["output"] = _bounded(output)
        print(json.dumps(event, ensure_ascii=False), flush=True)
        self.name = None


def _snapshot():
    """Take Pi's current work without staging, committing or moving a draft ref."""
    with tempfile.TemporaryDirectory() as folder:
        exclude = Path(folder) / "exclude"
        artifacts.ignore_outputs(exclude)
        env = dict(os.environ, GIT_INDEX_FILE=str(Path(folder) / "index"))
        project.git("read-tree", "HEAD", env=env)
        project.git("-c", f"core.excludesFile={exclude}", "add", "-A", "--", ".", env=env)
        tree = project.git("write-tree", env=env)
        return project.git("commit-tree", tree, "-m", "Test working files")


def _bundle(*args, data=b"", cwd=None):
    # Keep the binary transfer on pipes. Even a killed installer leaves no
    # bundle file on the persistent disk.
    return subprocess.run(
        ["git", "--no-replace-objects", "-c", "core.hooksPath=/dev/null",
         "-c", "core.fsync=committed", "bundle", *args],
        cwd=cwd, input=data, capture_output=True, check=True, timeout=45,
    ).stdout


def export_release(oid, progress):
    """Export a parentless commit so the draft's history remains private."""
    project.require_commit(oid)
    if not project.ready(oid):
        raise ValueError("The selected commit has no app entry point")
    if any(entry.startswith("160000 ") for entry in project.git("ls-tree", "-rz", oid).split("\0")):
        raise ValueError("Include submodule files directly before publishing")
    try:
        build, roots = artifacts.configuration(project.manifest(oid))
        if roots:
            stage = artifacts.stage(oid, build, roots, packaging=lambda: progress.begin("package"))
            with stage as (repo, empty):
                return _export(repo, project.git("-C", repo, "write-tree"), empty)
    except (ValueError, OSError, RuntimeError, subprocess.SubprocessError) as error:
        with (project.DATA / "lumi-build.log").open("a") as log:
            print("Git or build command failed." if isinstance(error, subprocess.SubprocessError)
                  else error, file=log)
        raise
    progress.begin("package")
    return _export(project.ROOT, project.git("rev-parse", oid + "^{tree}"), [])


def _export(repo, tree, empty):
    # Git stores file modes and contents, but cannot check out empty folders.
    # Keep those paths with this release so a restart needs only the commit.
    message = "Published app"
    if empty:
        message += "\n\n" + json.dumps(empty)
    head = project.git("-C", repo, "commit-tree", tree, "-F", "-", data=message.encode())
    ref = "refs/lumi/export/" + uuid.uuid4().hex
    project.git("-C", repo, "update-ref", ref, head)
    try:
        payload = _bundle("create", "-", ref, cwd=repo)
        return {"commit": head, "bundle": base64.b64encode(payload).decode("ascii")}
    finally:
        project.git("-C", repo, "update-ref", "-d", ref, head)


def _folders(head, previous):
    # A checkout removes stale tracked files. Also remove untracked leftovers
    # in release-owned paths, including paths no longer declared by the app.
    _, roots = artifacts.configuration(project.manifest(head))
    old = artifacts.configuration(project.manifest(previous))[1] if previous != head else []
    if previous != head and (roots or old):
        project.git("--literal-pathspecs", "clean", "-ffdxq", "--", *roots, *old)
    if roots:
        for name in json.loads(project.git("log", "-1", "--format=%b", head) or "[]"):
            folder = artifacts.path(name)
            if not any(folder.is_relative_to(root) for root in roots):
                raise ValueError("Unexpected empty artifact directory")
            artifacts.make_directory(project.ROOT, folder)


def _pin(oid):
    # Published commits have no parents. Give each its own permanent ref
    # before moving HEAD or running any user-provided install command.
    project.git("update-ref", "refs/lumi/releases/" + oid, oid)


def _checkout_saved(oid):
    """Reconcile an interrupted update against SQLite's last accepted release."""
    project.require_commit(oid)
    _pin(oid)
    project.settle_packages(oid)
    previous = project.git("rev-parse", "HEAD")
    project.git("reset", "--hard", oid)
    _folders(oid, previous)


def _check_http():
    # GET only on the disposable server. Never follow redirects, send credentials
    # or copy response data. A 4xx (e.g. sign-in required) is a working listener.
    with closing(HTTPConnection("127.0.0.1", serve.PORT, timeout=5)) as connection:
        connection.request("GET", "/")
        with connection.getresponse() as response:
            if not 200 <= response.status < 500:
                raise RuntimeError(f"GET / returned HTTP {response.status}")


def _start(head, progress, *, test=False):
    progress.begin("start")
    project.refresh("publish")
    progress.begin("services")
    supervision.wait_services(serve.CONTROL / "services.sock", project.manifest(head), test=test)
    if test:
        progress.begin("http")
        _check_http()
    elif not serve.ready():
        raise project.LaunchError("The web server stopped while waiting for services.")


def _install(head, state, progress):
    progress.begin("install")
    previous = state["previous"]
    if state.get("rollback"):
        if previous is None or "bundle" in state:
            raise ValueError("Expected an existing release")
        project.require_commit(head)
        try:
            pinned = project.git("rev-parse", "--verify", "refs/lumi/releases/" + head)
        except subprocess.CalledProcessError as error:
            raise project.MissingSource("The selected release is missing") from error
        if pinned != head:
            raise project.MissingSource("The selected release is missing")
    if previous is None:
        base = project.initialize({"commit": None, "create": True})
    else:
        _checkout_saved(previous)
        base = previous

    if not state.get("rollback"):
        payload = base64.b64decode(state["bundle"], validate=True)
        # Debian's Git 2.39 accepts "-" for bundle creation but treats it as a
        # literal filename when reading. Open the same stdin pipe by its path.
        oid, ref = _bundle("unbundle", "/proc/self/fd/0", data=payload).decode("ascii").split()
        if oid != head or not ref.startswith("refs/lumi/export/") or not project.has_commit(oid):
            raise ValueError("Invalid published app bundle")
    if project.git("rev-list", "--parents", "-1", head) != head or not project.ready(head):
        raise ValueError("Invalid published app tree")
    _pin(head)
    try:
        project.git("restore", "--source", head, "--worktree", "--staged", "--", ".")
        _folders(head, base)
        with project.dependencies(base, head, publishing=True):
            try:
                _start(head, progress, test=state.get("test", False))
                project.git("update-ref", "HEAD", head, base)
            except Exception:
                # Stop rejected processes before restoring dependencies and source.
                with suppress(project.LaunchError):
                    project.refresh("stop")
                raise
    except Exception:
        project.git("reset", "--hard", base)
        _folders(base, head)
        # The host restarts the accepted release after disconnecting the staged network.
        raise


def operation(action, state):
    """Install a new candidate, return to a pinned release or reopen accepted code."""
    progress = Progress(state.get("deployment"))
    try:
        if action == "export":
            progress.begin("build")
            head = _snapshot() if state.get("test") else state["commit"]
            result = export_release(head, progress)
            if state.get("test"):
                result["services"] = project.service_config(head)
        elif action == "release":
            head = state["commit"]
            if "bundle" in state or state.get("rollback"):
                _install(head, state, progress)
            else:
                _checkout_saved(head)
                if state.get("recover"):
                    _start(head, progress)
                else:
                    project.refresh()
            result = {"commit": head}
        else:
            raise ValueError("Unknown publication operation")
    except Exception as error:
        progress.finish(error)
        raise
    progress.finish()
    return result
