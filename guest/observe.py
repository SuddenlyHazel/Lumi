"""Bounded, unprivileged inspection of an already running guest."""
import json
import os
from pathlib import Path
import stat
import sys


def tail(path):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
        with os.fdopen(fd, "rb", buffering=0) as stream:
            meta = os.fstat(fd)
            if not stat.S_ISREG(meta.st_mode):
                return None
            start = max(0, meta.st_size - 8192)
            stream.seek(start)
            data = stream.read(8192)
            if start:
                data = data.partition(b"\n")[2]
            return data.decode(errors="replace")
    except OSError:
        return None


def inspect():
    memory = {}
    for line in Path("/proc/meminfo").read_text().splitlines():
        name, value, *_ = line.split()
        memory[name] = int(value) * 1024
    disk = os.statvfs("/data")
    tasks = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit() or int(entry.name) == os.getpid():
            continue
        try:
            name, _, fields = (entry / "stat").read_text(errors="replace").rpartition(")")
            values = fields.split()
            tasks.append(dict(pid=int(entry.name), name=name.partition("(")[2][:32],
                              rss=int(values[21]) * os.sysconf("SC_PAGE_SIZE"),
                              seconds=(int(values[11]) + int(values[12])) // os.sysconf("SC_CLK_TCK")))
        except (OSError, ValueError, IndexError):
            continue
    report = None
    try:
        sys.path.insert(0, "/opt/lumi")
        import supervision
        report = supervision.query("/tmp/lumi-server/services.sock")
    except (OSError, ValueError, ImportError):
        pass
    return dict(memory=memory["MemTotal:"] - memory["MemAvailable:"],
                total=memory["MemTotal:"], disk=(disk.f_blocks - disk.f_bfree) * disk.f_frsize,
                size=disk.f_blocks * disk.f_frsize, report=report,
                processes=sorted(tasks, key=lambda t: -t["rss"])[:32])


if __name__ == "__main__":
    if sys.argv[1] == "logs":
        print(json.dumps(dict(server=tail("/data/lumi-server.log"),
                              build=tail("/data/lumi-build.log"),
                              packages=tail("/var/log/lumi-packages.log")), ensure_ascii=False))
    else:
        print(json.dumps(inspect()))
