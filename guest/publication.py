"""Transfer a saved tree once, then serve it from the publication's Git disk."""
import base64
import json
import subprocess
import uuid

import artifacts
import project


def _bundle(*args, data=b"", cwd=None):
    # Keep the binary transfer on pipes. Even a killed installer leaves no
    # bundle file on the persistent disk.
    return subprocess.run(
        ["git", "--no-replace-objects", "-c", "core.hooksPath=/dev/null",
         "-c", "core.fsync=committed", "bundle", *args],
        cwd=cwd, input=data, capture_output=True, check=True, timeout=45,
    ).stdout


def export_release(oid):
    """Export a parentless commit so the draft's history remains private."""
    project.require_commit(oid)
    if not project.ready(oid):
        raise ValueError("The selected commit has no app entry point")
    if any(entry.startswith("160000 ") for entry in project.git("ls-tree", "-rz", oid).split("\0")):
        raise ValueError("Include submodule files directly before publishing")
    try:
        build, roots = artifacts.configuration(project.manifest(oid))
        if roots:
            with artifacts.stage(oid, build, roots) as (repo, empty):
                return _export(repo, project.git("-C", repo, "write-tree"), empty)
    except (ValueError, OSError, RuntimeError, subprocess.SubprocessError) as error:
        with (project.DATA / "lumi-build.log").open("a") as log:
            print(error, file=log)
        raise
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


def _install(head, bundle, previous):
    if previous is None:
        base = project.initialize({"commit": None, "create": True})
    else:
        _checkout_saved(previous)
        base = previous

    payload = base64.b64decode(bundle, validate=True)
    # Debian's Git 2.39 accepts "-" for bundle creation but treats it as a
    # literal filename when reading. Open the same stdin pipe by its path.
    oid, ref = _bundle("unbundle", "/proc/self/fd/0", data=payload).decode("ascii").split()
    if oid != head or not ref.startswith("refs/lumi/export/") or not project.has_commit(oid):
        raise ValueError("Invalid published app bundle")
    if project.git("rev-list", "--parents", "-1", oid) != oid or not project.ready(oid):
        raise ValueError("Invalid published app tree")
    _pin(head)
    try:
        project.git("restore", "--source", head, "--worktree", "--staged", "--", ".")
        _folders(head, base)
        with project.dependencies(base, head, publishing=True):
            project.refresh("publish")
            project.git("update-ref", "HEAD", head, base)
    except Exception:
        project.git("reset", "--hard", base)
        _folders(base, head)
        # The host restarts the accepted release after disconnecting the staged network.
        raise


def operation(action, state):
    """Called under the guest workspace lock for export, install or wake."""
    head = state["commit"]
    if action == "export":
        return export_release(head)
    if action != "release":
        raise ValueError("Unknown publication operation")
    if "bundle" in state:
        _install(head, state["bundle"], state["previous"])
    else:
        _checkout_saved(head)
        project.refresh()
    return {"commit": head}
