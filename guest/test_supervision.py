"""Check process groups with real sockets and retry deadlines with a manual clock."""
import os
from pathlib import Path
import socket
import sys
import tempfile
import time
import unittest

import supervision as jobs


def broker(**updates):
    spec = dict(name="broker", command="exit 0", restart="always", tcpExport="mqtt")
    return {**spec, **updates}


def config(*specs, port=1883):
    return dict(jobs=list(specs), exports={"mqtt": dict(protocol="tcp", port=port)})


class Services(unittest.TestCase):
    def test_invalid_jobs(self):
        jobs.validate(config("echo once", broker()))
        for specs in [[broker(), broker()], [broker(name="")], [" "], [broker(command="")],
                      [broker(extra="")], [broker(restart="no")], [broker(tcpExport="missing")]]:
            with self.assertRaises(ValueError):
                jobs.validate(config(*specs))
        udp = config(broker())
        udp["exports"]["mqtt"]["protocol"] = "udp"
        with self.assertRaises(ValueError):
            jobs.validate(udp)

    def test_one_shot_and_bounded_retries(self):
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory) / "runs"
            supervisor = jobs.Supervisor(config(f"echo once >> {target}", broker()), os.environ)
            self.addCleanup(supervisor.close)
            once, job = supervisor.jobs
            for item in supervisor.jobs:
                item.start(0)
                item.proc.wait(2)
                item.tick(0, {})
            self.assertEqual(once.state, "finished")
            for now in (1, 3, 7):
                self.assertEqual(job.next_start, now)
                job.tick(now, {})
                job.proc.wait(2)
                job.tick(now, {})
            self.assertEqual(job.state, "failed")
            job.tick(200, {})
            once.tick(200, {})
            self.assertEqual(target.read_text(), "once\n")
            retry = {"name": job.name, "generation": "stale"}
            self.assertEqual(supervisor.snapshot(retry, 8080), {"conflict": True})
            retry["generation"] = supervisor.generation
            self.assertEqual(supervisor.snapshot(retry, 8080)["jobs"][1]["retries"], 0)
            self.assertEqual(job.state, "retrying")
            self.assertEqual(supervisor.snapshot(retry, 8080), {"conflict": True})

    def test_wrong_owner_and_missing_listener(self):
        with socket.socket() as other:
            other.bind(("127.0.0.1", 0))
            other.listen()
            supervisor = jobs.Supervisor(config(broker(command="exec sleep 80"),
                                                port=other.getsockname()[1]), os.environ)
            self.addCleanup(supervisor.close)
            job = supervisor.jobs[0]
            job.start(0)
            job.tick(19, jobs.listeners())
            self.assertEqual(job.state, "starting")
            job.tick(20, jobs.listeners())
            self.assertEqual(job.reason, "timeout")
            self.assertEqual(job.state, "retrying")

    def test_listener_recovery_and_process_isolation(self):
        with socket.socket() as free:
            free.bind(("127.0.0.1", 0))
            port = free.getsockname()[1]
        command = f"{sys.executable} -m http.server {port} --bind 127.0.0.1"
        supervisor = jobs.Supervisor(config(broker(command=command), "exec sleep 80", port=port), os.environ)
        self.addCleanup(supervisor.close)
        job, sibling = supervisor.jobs
        job.start(0)
        sibling.start(0)
        pid = sibling.proc.pid
        for _ in range(100):
            job.tick(1, jobs.listeners())
            if job.state == "listening":
                break
            time.sleep(0.02)
        self.assertEqual(job.state, "listening")
        job.count = 2
        job.tick(61, jobs.listeners())
        self.assertEqual(job.count, 0)
        job.tick(62, {})
        job.tick(66, {})
        self.assertEqual(job.state, "starting")
        job.tick(67, {})
        self.assertEqual(job.reason, "lost")
        self.assertEqual(sibling.proc.pid, pid)
        self.assertIsNone(sibling.proc.poll())
        supervisor.close()
        self.assertIsNotNone(sibling.proc.poll())
        self.assertNotIn(port, jobs.listeners())
