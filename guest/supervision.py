"""Guest-only background jobs. Only send structured events to the owner."""
from collections import deque
from contextlib import suppress
import json
import os
from pathlib import Path
import re
import signal
import socket
import subprocess
import time
import uuid

STARTUP = 20
RETRIES = (1, 2, 4)
MAX_PACKET = 65536


def validate(config):
    jobs = config.get("jobs", [])
    if not isinstance(jobs, list):
        raise ValueError("lumi.json jobs must be an array")
    names = set()
    for spec in jobs:
        if isinstance(spec, str) and spec.strip():
            continue
        if (not isinstance(spec, dict) or spec.keys() - {"name", "command", "restart", "tcpExport"}
                or not isinstance(spec.get("command"), str) or not spec["command"].strip()
                or spec.get("restart") != "always"):
            raise ValueError("Use a command or a named job with restart set to always")
        name = spec.get("name")
        if not isinstance(name, str) or not re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", name) or name in names:
            raise ValueError("Use unique job names with lowercase letters, digits and hyphens")
        names.add(name)
        if "tcpExport" in spec:
            key = spec["tcpExport"]
            exports = config.get("exports")
            export = exports.get(key) if isinstance(exports, dict) and isinstance(key, str) else None
            if (not isinstance(export, dict) or export.get("protocol") != "tcp"
                    or type(export.get("port")) is not int or not 1024 <= export["port"] <= 65535
                    or export["port"] in (8080, 40587)):
                raise ValueError("tcpExport must name a valid TCP export")
    if len(jobs) > 128:
        raise ValueError("Use at most 128 jobs")


def listeners(protocol="tcp"):
    """Map listening TCP and unconnected UDP sockets without sending probes."""
    ports = {}
    state = {"tcp": "0A", "udp": "07"}[protocol]
    with open("/proc/net/" + protocol, encoding="ascii") as table:
        next(table)
        for line in table:
            fields = line.split()
            address, port = fields[1].split(":")
            if fields[3] == state and address in ("00000000", "0100007F"):
                ports.setdefault(int(port, 16), set()).add("socket:[" + fields[9] + "]")
    return ports


def owns_socket(group, sockets):
    if not sockets:
        return False
    for path in Path("/proc").iterdir():
        if not path.name.isdigit():
            continue
        with suppress(ProcessLookupError, PermissionError, FileNotFoundError):
            if os.getpgid(int(path.name)) == group:
                for fd in (path / "fd").iterdir():
                    with suppress(FileNotFoundError):
                        if os.readlink(fd) in sockets:
                            return True
    return False


def send(group, sig):
    with suppress(ProcessLookupError):
        os.killpg(group, sig)


class Job:
    def __init__(self, spec, index, config, env):
        self.supervised = isinstance(spec, dict)
        if not self.supervised:
            spec = {"name": f"Job {index}", "command": spec}
        self.name = spec["name"]
        self.command = spec["command"]
        self.port = config["exports"][spec["tcpExport"]]["port"] if "tcpExport" in spec else None
        self.env = env
        self.proc = None
        self.count = 0
        self.events = deque(maxlen=5)
        self.next_start = None
        self.reason = None
        self.exit_code = None
        self.state = "starting"

    def event(self, state):
        self.state = state
        self.events.append({"at": int(time.time()), "state": state})

    def start(self, now):
        self.started = now
        self.healthy = self.missing = self.next_start = self.killing = None
        self.event("starting")
        try:
            # One-shot commands retain the app's process group, so teardown
            # still catches descendants after their shell has exited.
            self.proc = subprocess.Popen(self.command, shell=True, env=self.env,
                                         stdin=subprocess.DEVNULL,
                                         process_group=0 if self.supervised else -1)
        except OSError:
            self.failed(now, "launch")

    def failed(self, now, reason, code=None):
        self.reason = reason
        self.exit_code = code
        print(f"{self.name}: {reason} (exit {code})", flush=True)
        if not self.supervised:
            self.proc = None
            self.event("finished" if code == 0 else "failed")
            return
        if reason == "exit":
            self.event("exited")
        # The shell may have exited before its children. Retire the group
        # before starting another copy, without stalling sibling jobs.
        if self.proc:
            send(self.proc.pid, signal.SIGTERM)
            self.killing = now + 0.75
        if self.count == len(RETRIES):
            self.event("failed")
        else:
            self.next_start = now + RETRIES[self.count]
            self.count += 1
            self.event("retrying")

    def tick(self, now, ports):
        if self.killing is not None:
            if now < self.killing:
                return
            send(self.proc.pid, signal.SIGKILL)
            if self.proc.poll() is None:
                return
            self.killing = self.proc = None
        if self.next_start is not None and now >= self.next_start:
            self.start(now)
        if not self.proc:
            return
        code = self.proc.poll()
        if code is not None:
            self.failed(now, "exit", code)
        elif self.port and not owns_socket(self.proc.pid, ports.get(self.port)):
            if self.healthy is not None:
                self.healthy = None
                self.missing = now
                self.event("starting")
            if self.missing is not None:
                if now - self.missing >= 5:
                    self.failed(now, "lost")
            elif now - self.started >= STARTUP:
                self.failed(now, "timeout")
        elif self.healthy is None:
            self.healthy = now
            self.missing = None
            self.event("listening" if self.port else "running")
        elif now - self.healthy >= 60:
            self.count = 0

    def report(self, now):
        return dict(name=self.name, state=self.state, supervised=self.supervised,
                    port=self.port, retries=self.count, reason=self.reason, exitCode=self.exit_code,
                    retryIn=None if self.next_start is None else max(0, self.next_start - now),
                    events=list(self.events))


class Supervisor:
    def __init__(self, config, env):
        self.generation = uuid.uuid4().hex
        self.jobs = [Job(spec, i, config, env) for i, spec in enumerate(config.get("jobs", []), 1)]
        self.checked = any(job.port for job in self.jobs)

    def tick(self):
        now = time.monotonic()
        ports = listeners() if self.checked else {}
        for job in self.jobs:
            job.tick(now, ports)

    def snapshot(self, retry, web_port):
        now = time.monotonic()
        if retry:
            for job in self.jobs:
                if (retry == {"generation": self.generation, "name": job.name}
                        and job.state == "failed" and job.supervised):
                    job.count = 0
                    job.next_start = now
                    job.event("retrying")
                    break
            else:
                return {"conflict": True}
        return dict(generation=self.generation, web=web_port in listeners(),
                    jobs=[job.report(now) for job in self.jobs])

    def close(self):
        active = [j.proc for j in self.jobs if j.supervised and j.proc]
        one_shots = [j.proc for j in self.jobs if not j.supervised and j.proc]
        for child in one_shots:
            child.terminate()
        for child in active:
            send(child.pid, signal.SIGTERM)
        deadline = time.monotonic() + 1
        while (active or one_shots) and time.monotonic() < deadline:
            one_shots = [child for child in one_shots if child.poll() is None]
            for child in active.copy():
                child.poll()
                try:
                    os.killpg(child.pid, 0)
                except ProcessLookupError:
                    active.remove(child)
            if active or one_shots:
                time.sleep(0.03)
        for child in one_shots:
            child.kill()
            child.wait(timeout=0.5)
        for child in active:
            send(child.pid, signal.SIGKILL)
            child.wait(timeout=0.5)


def query(path, retry=None):
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as client:
        client.settimeout(1)
        client.connect(str(path))
        client.sendall(json.dumps(retry).encode())
        return json.loads(client.recv(MAX_PACKET))


class FailedJob(RuntimeError):
    def __init__(self, job):
        super().__init__(f"{job['name']}: {job['reason'] or 'not ready'}")
        self.returncode = job["exitCode"]


def _pending_job(path, required):
    try:
        jobs = {job["name"]: job for job in query(path)["jobs"]}
    except (OSError, ValueError):
        return "The service supervisor did not respond"
    for name in required:
        job = jobs.get(name)
        if job and job["state"] == "failed":
            raise FailedJob(job)
        if not job or job["state"] != ("listening" if job["port"] else "running"):
            return f"{name} did not become ready"


def _missing_listener(exports):
    protocols = {spec["protocol"] for spec in exports.values()}
    sockets = {protocol: listeners(protocol) for protocol in protocols}
    for name, spec in exports.items():
        if spec["port"] not in sockets[spec["protocol"]]:
            return f"{name} is not listening on {spec['protocol']} port {spec['port']}"


def wait_services(path, config, *, test=False):
    """Check supervised TCP jobs on release and all declared listeners in a test."""
    required = [job["name"] for job in config.get("jobs", [])
                if isinstance(job, dict) and (test or "tcpExport" in job)]
    # The host validates the test snapshot's declarations before boot.
    exports = config.get("exports", {}) if test else {}
    deadline = time.monotonic() + STARTUP
    while True:
        pending = _pending_job(path, required) if required else None
        pending = pending or _missing_listener(exports)
        if not pending:
            return
        if time.monotonic() >= deadline:
            raise RuntimeError(pending)
        time.sleep(0.1)
