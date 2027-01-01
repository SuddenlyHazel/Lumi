"""Transfer a saved tree once, then serve it from the publication's Git disk."""
import base64
import subprocess
import uuid

import project


def _bundle(*args, data=b""):
    # Keep the binary transfer on pipes. Even a killed installer leaves no
    # bundle file on the persistent disk.
    return subprocess.run(
        ["git", "--no-replace-objects", "-c", "core.hooksPath=/dev/null",
         "-c", "core.fsync=committed", "bundle", *args],
        input=data, capture_output=True, check=True, timeout=45,
    ).stdout


def export_release(oid):
    """Export a parentless commit so the draft's history remains private."""
    project.require_commit(oid)
    if not project.ready(oid):
        raise ValueError("The selected commit has no app entry point")
    if any(entry.startswith("160000 ") for entry in project.git("ls-tree", "-rz", oid).split("\0")):
        raise ValueError("Include submodule files directly before publishing")
    tree = project.git("rev-parse", oid + "^{tree}")
    head = project.git("commit-tree", tree, "-m", "Published app")
    ref = "refs/lumi/export/" + uuid.uuid4().hex
    project.git("update-ref", ref, head)
    try:
        payload = _bundle("create", "-", ref)
        return {"commit": head, "bundle": base64.b64encode(payload).decode("ascii")}
    finally:
        project.git("update-ref", "-d", ref, head)


def _pin(oid):
    # Published commits have no parents. Give each its own permanent ref
    # before moving HEAD or running any user-provided install command.
    project.git("update-ref", "refs/lumi/releases/" + oid, oid)


def _checkout_saved(oid):
    """Reconcile an interrupted update against SQLite's last accepted release."""
    project.require_commit(oid)
    _pin(oid)
    project.settle_packages(oid)
    project.git("reset", "--hard", oid)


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
        with project.dependencies(base, head, publishing=True):
            project.refresh("publish")
            project.git("update-ref", "HEAD", head, base)
    except Exception:
        project.git("reset", "--hard", base)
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
