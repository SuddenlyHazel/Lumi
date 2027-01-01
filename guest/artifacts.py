"""Build and collect explicitly declared release files inside the draft VM."""
from contextlib import contextmanager, suppress
import json
import os
from pathlib import Path
import shutil
import signal
import stat
import subprocess
import tempfile

import project

BUILD_TIMEOUT = 600
# Both workers and the host hold an in-memory Git bundle during transfer.
MAX_BYTES = 128 * 1024 * 1024
MAX_ENTRIES = 20000


def private(name):
    name = name.lower()
    return (name in {".git", ".gitconfig", ".gitattributes", ".gitignore", ".gitmodules",
                     ".ssh", ".gnupg", ".aws", ".kube", ".envrc", ".npmrc", ".netrc",
                     ".git-credentials", ".pypirc", "secrets.json", "credentials.json",
                     "id_rsa", "id_ecdsa", "id_ed25519", ".env"}
            or name.startswith(".env.") and name != ".env.example"
            or name.endswith((".pem", ".key", ".p12", ".pfx", ".db", ".log"))
            or ".db-" in name or ".sqlite" in name)


def path(name):
    if (not isinstance(name, str) or not name or "\\" in name or "\0" in name
            or any(c in name for c in "\r\n")):
        raise ValueError("Expected a workspace-relative artifact path")
    parts = name.removeprefix("./").removesuffix("/").split("/")
    if parts[0] == "lumi.json" or any(p in ("", ".", "..") or private(p) for p in parts):
        raise ValueError(f"Unsafe artifact path: {name!r}")
    return Path(*parts)


def configuration(config):
    build = config.get("build")
    if "build" in config and (not isinstance(build, str) or not build.strip() or "\0" in build):
        raise ValueError("lumi.json build must be a nonempty command")
    if "artifacts" not in config and not build:
        return None, []
    names = config.get("artifacts")
    if not isinstance(names, list) or not names or len(names) > MAX_ENTRIES:
        raise ValueError("Declare a nonempty list of artifacts in lumi.json")
    roots = [path(name) for name in names]
    unique = set(roots)
    if len(unique) != len(roots) or any(unique.intersection(p.parents) for p in roots):
        raise ValueError("Declare each artifact once, without overlapping paths")
    return build, roots


def ignore_outputs(exclude=None):
    """Keep previously generated files ignored even if a later edit drops the declaration."""
    manifest = project.ROOT / "lumi.json"
    if (manifest.is_symlink() or not manifest.is_file()
            or manifest.stat().st_size > project.MAX_MANIFEST_BYTES):
        return
    # Keep a partially written manifest editable. Publication validates it again.
    with suppress(ValueError, RecursionError):
        config = json.loads(manifest.read_text())
        if not isinstance(config, dict) or not isinstance(config.get("artifacts"), list):
            return
        patterns = {"target/"}
        for name in config["artifacts"]:
            with suppress(ValueError):
                root = str(path(name))
                # Anchor at the workspace root. Names are literal, including glob characters.
                patterns.add("/" + "".join("\\" + c if c in "*?[] " else c for c in root))
        if exclude is None:
            exclude = project.ROOT / ".git/info/exclude"
        with exclude.open("a+") as stream:
            stream.seek(0)
            missing = patterns.difference(stream.read().splitlines())
            if missing:
                stream.write("\n" + "\n".join(sorted(missing)) + "\n")


class BuildFailed(ValueError):
    def __init__(self, code):
        super().__init__("The build command failed")
        self.returncode = code


def run(command, cwd):
    # Replacing the log lets diagnostics distinguish this build from earlier
    # output even when the new file has exactly the same length.
    with tempfile.NamedTemporaryFile(dir=project.DATA, delete=False) as log:
        os.replace(log.name, project.DATA / "lumi-build.log")
        with subprocess.Popen(["/bin/sh", "-c", command], cwd=cwd, start_new_session=True,
                              stdin=subprocess.DEVNULL, stdout=log, stderr=log) as proc:
            try:
                if code := proc.wait(timeout=BUILD_TIMEOUT):
                    raise BuildFailed(code)
            except subprocess.TimeoutExpired:
                with suppress(ProcessLookupError):
                    os.killpg(proc.pid, signal.SIGKILL)
                raise


@contextmanager
def directory(parent, name):
    fd = os.open(name, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
    try:
        yield fd
    finally:
        os.close(fd)


def collect(source, roots, destination):
    """Stage only declared outputs. Never open a file through a symbolic link."""
    links, empty = [], []
    count = size = 0

    def copy(parent, rel):
        nonlocal count, size
        count += 1
        if count > MAX_ENTRIES:
            raise ValueError("Too many artifact files")
        target = destination / rel
        mode = os.stat(rel.name, dir_fd=parent, follow_symlinks=False).st_mode
        if stat.S_ISDIR(mode):
            target.mkdir()
            with directory(parent, rel.name) as fd:
                names = [name for name in os.listdir(fd) if not private(name)]
                if not names:
                    empty.append(str(rel))
                for name in names:
                    copy(fd, rel / name)
        elif stat.S_ISLNK(mode):
            link = os.readlink(rel.name, dir_fd=parent)
            if os.path.isabs(link) or any(private(p) for p in Path(link).parts):
                raise ValueError(f"Unsafe artifact link: {rel}")
            target.symlink_to(link)
            links.append(target)
        elif stat.S_ISREG(mode):
            fd = os.open(rel.name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
            with os.fdopen(fd, "rb") as stream:
                info = os.fstat(fd)
                if not stat.S_ISREG(info.st_mode) or info.st_size > MAX_BYTES - size:
                    raise ValueError(f"Invalid or oversized artifact: {rel}")
                with target.open("xb") as out:
                    while chunk := stream.read(1024 * 1024):
                        size += len(chunk)
                        if size > MAX_BYTES:
                            raise ValueError("Artifacts exceed the transfer limit")
                        out.write(chunk)
                target.chmod(0o755 if info.st_mode & 0o111 else 0o644)
        else:
            raise ValueError(f"Expected a file or directory: {rel}")

    def descend(parent, root, parts):
        if not parts:
            copy(parent, root)
        else:
            with directory(parent, parts[0]) as fd:
                descend(fd, root, parts[1:])

    with directory(None, source) as fd:
        for root in roots:
            (destination / root).parent.mkdir(parents=True, exist_ok=True)
            try:
                descend(fd, root, root.parts[:-1])
            except FileNotFoundError as error:
                raise FileNotFoundError(f"Missing declared artifact: {root}") from error
    # Resolve only after copying, so unlisted draft files cannot satisfy a link.
    for link in links:
        validate_link(destination, link, roots)
    return empty


def validate_link(base, link, roots):
    # Check every hop, including ".." after a linked directory. A link that
    # leaves and re-enters this temporary tree could point elsewhere on release.
    pending = list(reversed(link.relative_to(base).parts))
    current = base
    hops = 0
    while pending:
        name = pending.pop()
        if name == "..":
            if current == base:
                raise ValueError("Artifact link escapes the workspace")
            current = current.parent
            continue
        current /= name
        if current.is_symlink():
            hops += 1
            if hops > 40:
                raise ValueError("Loop in artifact links")
            pending.extend(reversed(current.readlink().parts))
            current = current.parent
    if not current.exists() or not any(current.is_relative_to(base / root) for root in roots):
        raise ValueError(f"Link outside declared artifacts: {link}")


@contextmanager
def stage(oid, build, roots, *, packaging=None):
    """Create an independent release index backed by the saved source objects."""
    with tempfile.TemporaryDirectory() as temp:
        repo = Path(temp) / "release"
        repo.mkdir()
        project.git("-C", repo, "init", "-q", "--object-format=sha1")
        (repo / ".git/objects/info/alternates").write_text(str(project.ROOT / ".git/objects") + "\n")
        project.git("-C", repo, "read-tree", oid)
        source = project.ROOT
        if build:
            source = Path(temp) / "build"
            source.mkdir()
            project.git("-C", repo, "checkout-index", "--all", f"--prefix={source}/")
            run(build, source)
        else:
            # Prebuilt outputs may be ignored, but tracked inputs must still match the save.
            project.git("--literal-pathspecs", "diff", "--quiet", oid, "--", *roots)
        if packaging:
            packaging()
        empty = collect(source, roots, repo)
        project.git("-C", repo, "--literal-pathspecs", "rm", "-rqf", "--cached",
                    "--ignore-unmatch", "--", *roots)
        project.git("-C", repo, "--literal-pathspecs", "add", "-f", "--", *roots)
        yield repo, empty


def make_directory(root, rel):
    for part in rel.parts:
        root = root / part
        if root.is_symlink():
            raise ValueError("Linked artifact parent")
        root.mkdir(exist_ok=True)


def replace(roots, source, destination):
    """Back up or restore draft outputs, without merging different builds."""
    for root in roots:
        if any((source / parent).is_symlink() for parent in root.parents):
            raise ValueError("Linked artifact parent")
        make_directory(destination, root.parent)
        src, dst = source / root, destination / root
        if dst.is_symlink() or dst.is_file():
            dst.unlink()
        elif dst.is_dir():
            shutil.rmtree(dst)
        if src.is_symlink():
            dst.symlink_to(src.readlink())
        elif src.is_dir():
            shutil.copytree(src, dst, symlinks=True)
        elif src.is_file():
            shutil.copy2(src, dst)
