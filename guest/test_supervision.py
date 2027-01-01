"""Check process groups with real sockets and retry deadlines with a manual clock."""
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

import supervision as jobs


def broker(**updates):
    spec = dict(name="broker", command="exit 0", restart="always", tcpExport="mqtt")
    return {**spec, **updates}


def config(*specs, port=1883):
    return dict(jobs=list(specs), exports={"mqtt": dict(protocol="tcp", port=port)})


class Services(unittest.TestCase):
    def test_broker_restart_leaves_dashboard_and_sibling_in_place(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            endpoint = root / "services.sock"
            # Run the real server loop in its own session, as serve.control does.
            program = """
import serve, sys
from pathlib import Path
serve.CONTROL = Path(sys.argv[1])
serve.PORT = 0
serve.serve({"jobs": [
    {"name": "broker", "command": "echo $$ > broker.pid; exec sleep 30", "restart": "always"},
    "echo $$ > sibling.pid; exec sleep 30"
]})
"""
            with subprocess.Popen([sys.executable, "-c", program, directory], cwd=root,
                                  env=dict(os.environ, PYTHONPATH=str(Path(__file__).resolve().parent)),
                                  start_new_session=True) as app:
                try:
                    def pid(name):
                        return int((root / (name + ".pid")).read_text())

                    def wait_for_running(retries, previous=None):
                        for _ in range(100):
                            self.assertIsNone(app.poll())
                            try:
                                report = jobs.query(endpoint)
                                job = report["jobs"][0]
                                current, sibling = pid("broker"), pid("sibling")
                                if (job["state"] == "running" and job["retries"] == retries
                                        and current != previous):
                                    return report["generation"], current, sibling
                            except (FileNotFoundError, ConnectionRefusedError, ValueError):
                                pass  # The socket and PID files may still be opening.
                            time.sleep(0.04)
                        self.fail("Broker did not start")

                    generation, first, sibling = wait_for_running(0)
                    os.kill(first, signal.SIGKILL)
                    recovered, _, current_sibling = wait_for_running(1, first)
                    self.assertEqual(recovered, generation)
                    self.assertEqual(current_sibling, sibling)
                    os.kill(sibling, 0)
                finally:
                    app.terminate()
                    app.wait(timeout=4)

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
            self.assertEqual([event["state"] for event in job.events], ["starting", "exited", "retrying"])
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
        self.assertEqual(os.getpgid(pid), os.getpgrp())
        self.assertEqual(os.getpgid(job.proc.pid), job.proc.pid)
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

    def test_disposable_checks_require_tcp_and_udp_without_sending_traffic(self):
        with socket.socket() as tcp, socket.socket(type=socket.SOCK_DGRAM) as udp:
            tcp.bind(("127.0.0.1", 0))
            udp.bind(("0.0.0.0", 0))
            tcp.listen()
            tcp.setblocking(False)
            udp.setblocking(False)
            spec = {"exports": {"mqtt": {"protocol": "tcp", "port": tcp.getsockname()[1]},
                                "events": {"protocol": "udp", "port": udp.getsockname()[1]}}}
            jobs.wait_services(None, spec, test=True)
            with self.assertRaises(BlockingIOError):
                tcp.accept()
            with self.assertRaises(BlockingIOError):
                udp.recvfrom(1)
            udp.close()
            with patch.object(jobs, "STARTUP", 0), self.assertRaisesRegex(RuntimeError, "udp port"):
                jobs.wait_services(None, spec, test=True)
            jobs.wait_services(None, spec)
