"""Prepare, edit and restore the Git worktree in a draft VM."""
import fcntl
import hashlib
import json
import math
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager, suppress
from pathlib import Path

ROOT = Path("/workspace")
TOOLS_DIR = Path(__file__).resolve().parent
DATA = Path("/data")
VENV = Path("/opt/lumi/venv")
INSTALL_TIMEOUT = 35
MAX_MANIFEST_BYTES = 1024 * 1024
MAX_SERVICE_BYTES = 128 * 1024

# An unsaved draft has no commit in SQLite. Its empty baseline must survive
# a crash between Pi's first edit and the first accepted version.
BASELINE = "refs/lumi/baseline"

# Git stores versioned source. Installed dependencies, app data and credentials
# stay on the VM disk across turns, outside the Git tree.
EXCLUDES = """
node_modules/
__pycache__/
.venv/
venv/
.cache/
.pytest_cache/
.next/
dist/
target/
build/
coverage/
*.pyc
*.db
*.db-*
*.sqlite*
*.log
secrets.json
credentials.json
.envrc
.env
.env.*
!.env.example
*.pem
*.key
.npmrc
.netrc
"""


def git(*args, data=None, env=None):
    result = subprocess.run(
        [
            "git",
            "--no-replace-objects",
            "-c",
            "core.fsync=committed",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Lumi",
            "-c",
            "user.email=agent@lumi.local",
            *args,
        ],
        stdin=subprocess.DEVNULL if data is None else None, input=data,
        capture_output=True, env=env,
        timeout=45,
        check=True,
    )
    return result.stdout.decode().removesuffix("\n")


def tracked():
    return [s for s in git("ls-files", "-z").split("\0") if s]


def ready(oid):
    """Check the saved entry points, even if a build rewrote the live files."""
    names = [
        entry.split("\t", 1)[1]
        for entry in git("ls-tree", "-z", oid, "--", "index.html", "lumi.json").split("\0")
        if entry.startswith(("100644 ", "100755 "))
    ]
    if not names:
        return False
    try:
        git("grep", "-I", "-q", "[^[:space:]]", oid, "--", *names)
    except subprocess.CalledProcessError as error:
        if error.returncode == 1:  # No non-whitespace text.
            return False
        raise
    return True


def commit(message):
    import artifacts
    artifacts.ignore_outputs()
    git("add", "-A", "--", ".")
    if git("diff", "--cached", "--name-only", "-z"):
        git("commit", "-q", "-m", message)
    return git("rev-parse", "HEAD")


def has_commit(oid):
    if not isinstance(oid, str) or not re.fullmatch("[0-9a-f]{40}", oid):
        return False
    repo = ROOT / ".git"
    if not repo.is_dir() or repo.is_symlink():
        return False
    try:
        if git("cat-file", "-t", oid) != "commit":
            return False
        # A commit can still resolve with a missing tree or blob. Verify only
        # the selected tree's connectivity before changing packages or files.
        git("rev-list", "--objects", "--quiet", "--missing=error", oid + "^{tree}", "--")
        return True
    except subprocess.CalledProcessError:
        return False


class MissingSource(ValueError):
    """A required Git repository or commit is unavailable."""


def require_commit(oid):
    if not has_commit(oid):
        raise MissingSource("The saved Git version is missing")


def recover(base):
    """Keep interrupted edits on a recovery ref before returning to saved source."""
    pending = commit("Interrupted Lumi edit")
    if pending != base:
        git("update-ref", "refs/lumi/recovery/" + pending, pending)
        git("reset", "--hard", base)
        return True
    return False


def create_baseline(repo):
    """Publish the initialized repository in one rename on the workspace disk."""
    # The VM user can write /workspace but cannot create directories beside it.
    # Only a first boot can retry its own interrupted initialization.
    staging = repo.with_name(".lumi-git-init")
    if staging.is_symlink() or any(path != staging for path in ROOT.iterdir()):
        raise MissingSource("The workspace already contains files")
    if staging.exists():
        shutil.rmtree(staging)
    staging.mkdir(mode=0o700)
    git("-C", str(staging), "init", "-q", "-b", "main", "--object-format=sha1")
    candidate = staging / ".git"
    with (candidate / "info/exclude").open("a") as stream:
        stream.write(EXCLUDES)
    git("-C", str(staging), "commit", "--allow-empty", "-q", "-m", "New project")
    git("-C", str(staging), "update-ref", BASELINE, "HEAD")
    candidate.rename(repo)
    staging.rmdir()


def initialize(state):
    """Reopen only the commit accepted by the host, including after a lost ACK."""
    expected = state["commit"]
    repo = ROOT / ".git"
    if not repo.is_dir() or repo.is_symlink():
        if expected is not None or state.get("create") is not True:
            raise MissingSource("The saved Git version is missing")
        create_baseline(repo)
    if expected is None:
        try:
            expected = git("rev-parse", "--verify", BASELINE)
        except subprocess.CalledProcessError as error:
            raise MissingSource("The initial Git baseline is missing") from error
    require_commit(expected)
    settle_packages(expected)
    recover(expected)
    return expected


class LaunchError(RuntimeError):
    def __init__(self, message="", returncode=None):
        super().__init__(message)
        self.returncode = returncode


def refresh(action="refresh"):
    try:
        subprocess.run(
            [sys.executable, "-I", str(TOOLS_DIR / "serve.py"), action],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=45,
            check=True,
        )
    except (OSError, subprocess.SubprocessError) as error:
        raise LaunchError("App did not start. Check /data/lumi-server.log.",
                          getattr(error, "returncode", None)) from error


@contextmanager
def workspace(*, lock=True):
    ROOT.mkdir(mode=0o700, exist_ok=True)
    os.chdir(ROOT)
    # A canceled ACP process may still be restoring its checkpoint.
    fd = os.open(ROOT, os.O_DIRECTORY)
    try:
        if lock:
            fcntl.flock(fd, fcntl.LOCK_EX)
        yield
    finally:
        os.close(fd)


def unique_keys(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("Duplicate lumi.json key")
    return obj


def service_config(head):
    """Report the committed declarations. An invalid manifest disables routes
    while still letting the owner save the draft and ask Pi to repair it.
    """
    def finite_number(text):
        number = float(text)
        if not math.isfinite(number):
            raise ValueError("Invalid lumi.json number")
        return number

    def fits_receipt(value, depth=0):
        # The receipt travels through Node and Rust. Keep nested input and
        # lossy integers from breaking the surrounding save protocol.
        if isinstance(value, dict):
            return depth < 3 and all(fits_receipt(child, depth + 1) for child in value.values())
        if isinstance(value, int):
            return abs(value) < 2**53
        return not isinstance(value, (float, list))

    try:
        config = manifest(head, parse_float=finite_number, parse_constant=finite_number)
        services = {key: config[key] for key in ("imports", "exports") if key in config}
        if not fits_receipt(services):
            return None
        if len(json.dumps(services, ensure_ascii=False).encode()) > MAX_SERVICE_BYTES:
            return None
        return services
    except (ValueError, RecursionError):
        return None


def turn_result(base, head):
    if head != base:
        # The host can accept this commit before the bridge receives its ACK.
        # Keep it reachable even after a rollback or a later history rewrite.
        git("update-ref", "refs/lumi/commits/" + head, head)
    return {
        "ready": ready(head),
        "services": service_config(head),
        "baseCommit": base,
        "commit": head,
        "summary": git("log", "-1", "--format=%s", head) if head != base else "",
    }


def source_stamp():
    """Detect edits between Pi tool batches without staging files or reading app data."""
    stamp = hashlib.sha256()
    for name in git("ls-files", "-co", "--exclude-standard", "-z").split("\0"):
        if not name:
            continue
        try:
            info = (ROOT / name).lstat()
        except FileNotFoundError:
            continue
        stamp.update(name.encode() + b"\0")
        stamp.update(f"{info.st_mode}:{info.st_size}:{info.st_mtime_ns}:{info.st_ino}\0".encode())
    return stamp.hexdigest()


def manifest(commit, **options):
    entry = git("ls-tree", "-l", commit, "--", "lumi.json")
    if not entry:
        return {}
    mode, _, blob, size, _ = entry.split()
    if mode not in ("100644", "100755") or int(size) > MAX_MANIFEST_BYTES:
        raise ValueError("Invalid lumi.json file")
    config = json.loads(git("cat-file", "blob", blob), object_pairs_hook=unique_keys, **options)
    if not isinstance(config, dict):
        raise ValueError("lumi.json must be an object")
    return config


def install_command(commit):
    command = manifest(commit).get("install")
    if command is not None and (not isinstance(command, str) or not command.strip()):
        raise ValueError("lumi.json install must be a nonempty command")
    return command


def install_directories():
    """Packages and ignored frontend builds that can outlive a failed checkout."""
    return (ROOT / "node_modules", VENV, ROOT / "dist", ROOT / "build", ROOT / ".next")


def install_steps(base, head, *, publishing=False):
    changed = set(git("diff", "--name-only", "--no-renames", "-z", base, head).split("\0"))
    changed.discard("")
    npm = {"package.json", "package-lock.json"}
    manifests = npm | {"requirements.txt"}
    manifest_changed = any(Path(name).name in manifests for name in changed)
    if not changed or not (publishing or "lumi.json" in changed or manifest_changed):
        return [], []
    custom = install_command(head)
    modules = ROOT / "node_modules"
    if custom:
        # The live edit may have left a malformed config. Only the target
        # has to provide a valid setup command to recover by restoring it.
        try:
            previous = install_command(base)
        except ValueError:
            previous = None
        # A custom install can build the frontend from sources alone.
        if publishing or custom != previous or manifest_changed:
            return [["/bin/sh", "-c", custom]], install_directories()
        return [], []
    steps, packages = [], []
    if changed & npm and git("ls-tree", head, "--", "package.json"):
        package = json.loads(git("show", head + ":package.json"))
        if any(package.get(k) for k in ("dependencies", "devDependencies", "optionalDependencies")):
            locked = git("ls-tree", head, "--", "package-lock.json")
            action = ["ci"] if locked else ["install", "--no-package-lock"]
            steps.append(["npm", *action, "--no-audit", "--no-fund", "--prefer-offline"])
            packages.append(modules)
    if "requirements.txt" in changed and git("ls-tree", head, "--", "requirements.txt"):
        steps.append([sys.executable, "-m", "pip", "install", "--disable-pip-version-check",
                      "--no-input", "-r", "requirements.txt"])
        packages.append(VENV)
    return steps, packages


def save_packages(base, head, packages, outputs):
    # A restore can launch successfully but fail to commit on the host.
    # The next sync or edit tells us which package tree the host accepted.
    with tempfile.TemporaryDirectory(dir=ROOT / ".git") as directory:
        staging = Path(directory)
        for path in packages:
            if path.is_symlink():
                raise ValueError("Cannot replace a linked package directory")
            if path.is_file():
                shutil.copy2(path, staging / path.name)
            elif path.is_dir():
                shutil.copytree(path, staging / path.name, symlinks=True)
        if outputs:
            import artifacts
            (staging / "outputs").mkdir()
            artifacts.replace(outputs, ROOT, staging / "outputs")
        (staging / "state.json").write_text(json.dumps({
            "base": base, "head": head, "packages": [path.name for path in packages],
        }))
        staging.rename(ROOT / ".git/lumi-packages")


def settle_packages(accepted):
    backup = ROOT / ".git/lumi-packages"
    retired = backup.with_name("lumi-packages-retired")
    if retired.exists():
        shutil.rmtree(retired)
    if not backup.exists():
        return
    state = json.loads((backup / "state.json").read_text())
    if accepted == state["base"]:
        if (backup / "outputs").is_dir():
            import artifacts
            _, roots = artifacts.configuration(manifest(state["head"]))
            artifacts.replace(roots, backup / "outputs", ROOT)
        for path in install_directories():
            if path.name not in state["packages"]:
                continue
            # The venv's parent belongs to root. Restore contents in place.
            if path.is_symlink() or path.is_file():
                path.unlink()
            elif path.is_dir() and path != VENV:
                shutil.rmtree(path)
            elif path.is_dir():
                for item in path.iterdir():
                    if item.is_symlink() or not item.is_dir():
                        item.unlink()
                    else:
                        shutil.rmtree(item)
            saved = backup / path.name
            if saved.is_file():
                shutil.copy2(saved, path)
            elif saved.is_dir():
                shutil.copytree(saved, path, dirs_exist_ok=True, symlinks=True)
    elif accepted != state["head"]:
        raise ValueError("Unrecognized package revision")
    # A crash during deletion must not leave a partial backup marked pending.
    backup.rename(retired)
    shutil.rmtree(retired)


@contextmanager
def dependencies(base, head, *, publishing=False):
    steps, packages = install_steps(base, head, publishing=publishing)
    # Undo and History must run the restored code, not the previous binary.
    # The published VM already has the exact build in its release commit.
    import artifacts
    build, roots = (None, []) if publishing else artifacts.configuration(manifest(head))
    if not steps and not build:
        yield
        return
    save_packages(base, head, packages, roots if build else [])
    try:
        deadline = time.monotonic() + INSTALL_TIMEOUT
        with (DATA / "lumi-server.log").open("ab") as log:
            for step in steps:
                with subprocess.Popen(step, start_new_session=True, stdin=subprocess.DEVNULL,
                                      stdout=log, stderr=log) as proc:
                    try:
                        if code := proc.wait(timeout=max(0, deadline - time.monotonic())):
                            raise LaunchError("Dependencies did not install. Check /data/lumi-server.log.",
                                              code)
                    except subprocess.TimeoutExpired:
                        with suppress(ProcessLookupError):
                            os.killpg(proc.pid, signal.SIGKILL)
                        raise
        if build:
            with artifacts.stage(head, build, roots) as (repo, _):
                artifacts.replace(roots, repo, ROOT)
        yield
    except Exception:
        settle_packages(base)
        raise


def restore(state):
    target = state["targetCommit"]
    require_commit(target)
    base = initialize(state)
    if target == base:
        return turn_result(base, base)
    try:
        git("restore", "--source", target, "--staged", "--worktree", "--", ".")
        # The index now contains exactly the requested tree. A second restore
        # of the same contents is still a new event in the draft's history.
        git("commit", "--allow-empty", "-q", "-m", "Restore app version")
        head = git("rev-parse", "HEAD")
        result = turn_result(base, head)
        with dependencies(base, head):
            refresh()
        return result
    except Exception:
        if recover(base):
            refresh()
        raise


def operation(action, state):
    # The Pi bridge holds the workspace flock from begin through host ACK.
    if action == "begin":
        base = initialize({"commit": state["commit"]})
        return {"base": base, "files": tracked(), "commits": git("log", "-6", "--oneline"),
                "stamp": source_stamp()}
    if action == "preview":
        stamp = source_stamp()
        if stamp != state["stamp"]:
            try:
                refresh()
            except LaunchError:
                return {"stamp": stamp, "ready": False}
        return {"stamp": stamp, "ready": True}
    if action == "finish":
        names = git("status", "--porcelain", "--untracked-files=all").splitlines()
        head = commit("Update " + ", ".join(line[3:] for line in names[:3])[:120])
        result = turn_result(state["base"], head)
        changed = head != state["base"]
        if changed or state.get("browser") or state.get("touched"):
            try:
                refresh()
            except LaunchError:
                result["warning"] = "Lumi saved the changes, but the app couldn't start. Ask Lumi to fix it."
        if changed and not result["ready"]:
            result["warning"] = "Lumi saved the files. Ask Lumi to finish setting up the app to see a preview."
        return result
    if action == "rollback":
        if recover(state["base"]) or state.get("browser") or state.get("touched"):
            refresh()
        return {}
    if action in ("sync", "restore", "export", "release"):
        # Pi holds this lock throughout its turn, including a nested test.
        # Only the read-only export with a separate Git index can share it.
        with workspace(lock=not (action == "export" and state.get("test") is True)):
            if action in ("export", "release"):
                import publication
                return publication.operation(action, state)
            if action == "restore":
                return restore(state)
            return {"commit": initialize(state)}
    raise ValueError("Unknown project action")


if __name__ == "__main__":
    # Isolated Python omits sibling modules. Only add the installed helpers.
    sys.path.insert(0, str(TOOLS_DIR))
    sys.modules["project"] = sys.modules[__name__]
    state = json.loads(input())
    try:
        print(json.dumps(operation(sys.argv[1], state), ensure_ascii=False))
    except MissingSource as error:
        if not state.get("deployment"):
            print(str(error), file=sys.stderr)
        sys.exit(66)
    except Exception:
        # Deployment diagnostics travel only in bounded, private stage events.
        if state.get("deployment"):
            sys.exit(1)
        raise
