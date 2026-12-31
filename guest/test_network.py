"""Run the guest bridge on loopback with an isolated hosts file."""
import asyncio
import json
import os
from pathlib import Path
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import network


def frame(data):
    return len(data).to_bytes(2, "big") + data


def unused_port(ip="127.0.0.1", kind=socket.SOCK_STREAM):
    with socket.socket(socket.AF_INET, kind) as sock:
        sock.bind((ip, 0))
        return sock.getsockname()[1]


def request(op, **args):
    return json.dumps({"client": "hello", "op": op, **args}).encode() + b"\n"


def disconnect(writer):
    sock = writer.get_extra_info("socket")
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
    writer.transport.abort()


class Protocol(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        path = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.object(network, "BASE", path / "hosts-base"))
        self.enterContext(patch.object(network, "HOSTS", path / "hosts"))
        network.BASE.write_text("127.0.0.1 localhost\n")
        self.bridge = network.Bridge(b"hello", "ready")
        self.host = await asyncio.start_server(self.bridge.from_host, "127.0.0.1", 0)
        self.port = self.host.sockets[0].getsockname()[1]
        self.loop = asyncio.get_running_loop()
        self.writers = []
        self.alias = "weather"
        self.ip = network.address(self.alias)
        self.endpoint = (self.ip, unused_port(self.ip))
        self.route = dict(service="forecast", project="x", port=self.endpoint[1])

    async def asyncTearDown(self):
        self.host.close()
        self.bridge.close()
        for writer in self.writers:
            writer.close()
        await self.host.wait_closed()
        await asyncio.gather(*(w.wait_closed() for w in self.writers), return_exceptions=True)

    async def dial(self, address):
        reader, writer = await asyncio.open_connection(*address)
        self.writers.append(writer)
        return reader, writer

    async def control(self, op, **args):
        reader, writer = await self.dial(("127.0.0.1", self.port))
        writer.write(request(op, **args))
        return reader, writer

    async def reply(self, reader, ok=True):
        message = json.loads(await reader.readline())
        self.assertEqual(message["server"], "ready")
        self.assertIs(message["ok"], ok)
        return message

    async def configure(self, protocol, **overrides):
        self.route.update(protocol=protocol)
        self.route.update(overrides)
        reader, _ = await self.control("configure", imports={self.alias: self.route})
        await self.reply(reader)

    async def poll(self, protocol):
        reader, writer = await self.control("accept")
        info = await self.reply(reader)
        self.assertEqual((info["alias"], info["protocol"]), (self.alias, protocol))
        if protocol == "udp":
            writer.write(b"\x01")
        return reader, writer

    def udp(self):
        sock = self.enterContext(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
        sock.setblocking(False)
        sock.bind(("127.0.0.1", 0))
        return sock

    async def test_rejects_wrong_nonce_reserved_ports_and_invalid_imports(self):
        reader, _ = await self.control("stats", client="stale")
        self.assertEqual(await reader.read(), b"")
        for port in (53, 8080, 40587, 65536, "12345"):
            reader, _ = await self.control("connect", port=port, protocol="tcp")
            await self.reply(reader, ok=False)
        for alias in ("", "bad alias", "x\nother", "-bad", "short-", "x" * 64):
            reader, _ = await self.control("configure", imports={alias: self.route | {"protocol": "udp"}})
            await self.reply(reader, ok=False)
        self.assertFalse(self.bridge.imports)
        self.assertFalse(network.HOSTS.exists())

    async def test_failed_refresh_preserves_hosts_and_live_routes(self):
        await self.configure("tcp")
        old = network.HOSTS.read_text()
        self.assertEqual(old, f"127.0.0.1 localhost\n{self.ip} weather.lumi\n")
        app, _ = await self.dial(self.endpoint)
        remote, host = await self.poll("tcp")
        with socket.socket() as blocked:
            blocked.bind((network.address("extra"), 0))
            reader, _ = await self.control("configure", imports={
                "extra": dict(self.route, port=blocked.getsockname()[1]),
            })
            await self.reply(reader, ok=False)
        self.assertEqual(network.HOSTS.read_text(), old)
        await self.configure("tcp")
        host.write(b"reply")
        self.assertEqual(await app.readexactly(5), b"reply")
        await self.configure("tcp", project="replacement")
        for reader in (app, remote):
            with self.assertRaises(ConnectionResetError):
                await asyncio.wait_for(reader.read(), 2)
        reader, _ = await self.control("configure", imports={})
        await self.reply(reader)
        self.assertEqual(network.HOSTS.read_bytes(), network.BASE.read_bytes())
        with self.assertRaises(ConnectionRefusedError):
            await self.dial(self.endpoint)

    async def test_import_abandoned_accept_server_first_and_half_close(self):
        await self.configure("tcp")
        _, stale = await self.control("accept")
        stale.close()
        await stale.wait_closed()
        app, client = await self.dial(self.endpoint)
        remote, host = await self.poll("tcp")
        host.write(b"greeting")
        self.assertEqual(await app.readexactly(8), b"greeting")
        payload = bytes(range(256)) * 8192
        client.write(payload)
        client.write_eof()
        self.assertEqual(await remote.read(), payload)
        host.write(b"received")
        host.write_eof()
        self.assertEqual(await app.read(), b"received")

    async def test_ingress_waits_for_the_interface_without_an_application_probe(self):
        for protocol, kind in (("tcp", socket.SOCK_STREAM), ("udp", socket.SOCK_DGRAM)):
            with socket.socket(socket.AF_INET, kind) as service:
                port = unused_port(kind=kind)
                reader, _ = await self.control("ready", protocol=protocol, port=port)
                with self.assertRaises(TimeoutError):
                    await asyncio.wait_for(reader.readline(), 0.08)
                service.bind(("0.0.0.0", port))
                if protocol == "tcp":
                    self.assertFalse(network.listening(protocol, port, "192.0.2.1"))
                    service.listen()
                self.assertTrue(network.listening(protocol, port, "192.0.2.1"))
                await asyncio.wait_for(self.reply(reader), 1)
                service.setblocking(False)
                with self.assertRaises(BlockingIOError):
                    service.accept() if protocol == "tcp" else service.recvfrom(100)
            with socket.socket(socket.AF_INET, kind) as private:
                private.bind(("127.0.0.1", port))
                if protocol == "tcp":
                    private.listen()
                self.assertFalse(network.listening(protocol, port, "192.0.2.1"))

    async def test_host_loopback_peers_retain_their_address_and_port(self):
        peer = ("127.42.2.1", unused_port("127.42.2.1"))
        accepted = asyncio.Queue()
        server = await asyncio.start_server(lambda r, w: accepted.put_nowait(w), "127.0.0.1", 0)
        self.addCleanup(server.close)
        port = server.sockets[0].getsockname()[1]
        reader, _ = await self.control("connect", protocol="tcp", port=port, peer=peer)
        await self.reply(reader)
        service = await asyncio.wait_for(accepted.get(), 1)
        self.writers.append(service)
        self.assertEqual(service.get_extra_info("peername"), peer)
        udp = self.udp()
        reader, writer = await self.control("connect", protocol="udp", port=udp.getsockname()[1], peer=peer)
        await self.reply(reader)
        writer.write(frame(b""))
        self.assertEqual(await asyncio.wait_for(self.loop.sock_recvfrom(udp, 100), 1), (b"", peer))
        for invalid in (["192.0.2.1", 5000], ["127.0.0.1", 0], ["127.0.0.1", True], []):
            reader, _ = await self.control("connect", protocol="tcp", port=port, peer=invalid)
            await self.reply(reader, ok=False)

    async def test_loopback_client_cannot_connect_to_itself_before_service_starts(self):
        for protocol, kind in (("tcp", socket.SOCK_STREAM), ("udp", socket.SOCK_DGRAM)):
            with self.subTest(protocol=protocol):
                port = unused_port(kind=kind)
                reader, _ = await self.control("connect", protocol=protocol, port=port,
                                               peer=["127.0.0.1", port])
                await asyncio.wait_for(self.reply(reader, ok=False), 1)

    async def test_connect_delayed_tcp_listener_uses_first_socket(self):
        accepted = asyncio.Queue()
        port = unused_port()
        remote, host = await self.control("connect", protocol="tcp", port=port)
        await asyncio.sleep(0.08)
        server = await asyncio.start_server(lambda r, w: accepted.put_nowait((r, w)), "127.0.0.1", port)
        self.addCleanup(server.close)
        async with asyncio.timeout(3):
            await self.reply(remote)
            app, service = await accepted.get()
            self.writers.append(service)
            service.write(b"ready")
            self.assertEqual(await remote.readexactly(5), b"ready")
            host.write(b"data")
            host.write_eof()
            self.assertEqual(await app.read(), b"data")
            service.write(b"done")
            service.write_eof()
            self.assertEqual(await remote.read(), b"done")
            self.assertTrue(accepted.empty())

    async def test_partial_upload_reset_reaches_destination_and_caller(self):
        accepted = asyncio.Queue()
        server = await asyncio.start_server(lambda r, w: accepted.put_nowait((r, w)), "127.0.0.1", 0)
        self.addCleanup(server.close)
        async with asyncio.timeout(3):
            for from_host in (True, False):
                remote, host = await self.control("connect", protocol="tcp",
                                                 port=server.sockets[0].getsockname()[1])
                await self.reply(remote)
                app, service = await accepted.get()
                self.writers.append(service)
                receiver, sender = (app, host) if from_host else (remote, service)
                sender.write(b"partial")
                self.assertEqual(await receiver.readexactly(7), b"partial")
                disconnect(sender)
                with self.assertRaises(ConnectionResetError):
                    await receiver.read()

    async def test_unaccepted_tcp_timeout_is_a_reset(self):
        await self.configure("tcp")
        with patch.object(network, "ACCEPT_TIMEOUT", 0.05):
            reader, _ = await self.dial(self.endpoint)
            with self.assertRaises(ConnectionResetError):
                await asyncio.wait_for(reader.read(), 2)

    async def test_delayed_udp_binding_no_probe_zero_and_large_packets(self):
        port = unused_port(kind=socket.SOCK_DGRAM)
        remote, host = await self.control("connect", protocol="udp", port=port)
        with self.assertRaises(TimeoutError):
            await asyncio.wait_for(remote.readline(), 0.08)
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as service:
            service.setblocking(False)
            service.bind(("127.0.0.1", port))
            await self.reply(remote)
            for data in (b"first", b"", b"\x00\n" * 32753 + b"!"):
                host.write(frame(data))
                packet, peer = await self.loop.sock_recvfrom(service, 65535)
                self.assertEqual(packet, data)
                service.sendto(data, peer)
                self.assertEqual(await network.read_packet(remote), data)
            host.close()
            self.assertEqual(await remote.read(), b"")

    async def test_udp_separate_senders_reverse_replies_and_expiry(self):
        await self.configure("udp")
        first, second = self.udp(), self.udp()
        with patch.object(network, "UDP_IDLE", 0.2):
            peers = []
            for number, source in enumerate((first, second)):
                source.sendto(bytes([number]), self.endpoint)
                reader, writer = await self.poll("udp")
                self.assertEqual(await network.read_packet(reader), bytes([number]))
                peers.append((reader, writer, source))
            for _, writer, source in reversed(peers):
                for data in (b"reply", b"", b"a" * 65507):
                    writer.write(frame(data))
                    self.assertEqual(await self.loop.sock_recvfrom(source, 65535), (data, self.endpoint))
            for reader, _, _ in peers:
                self.assertEqual(await reader.read(), b"")
            first.sendto(b"new", self.endpoint)
            reader, _ = await self.poll("udp")
            self.assertEqual(await network.read_packet(reader), b"new")

    async def test_udp_burst_keeps_first_drops_new_and_reports_counts(self):
        await self.configure("udp")
        a, b = self.udp(), self.udp()
        with (patch.object(network, "MAX_FLOWS", 1),
              patch.object(network, "MAX_PACKETS", 2),
              patch.object(network, "MAX_PENDING_BYTES", 4)):
            a.sendto(b"one", self.endpoint)
            a.sendto(b"two", self.endpoint)  # bytes
            a.sendto(b"", self.endpoint)
            a.sendto(b"", self.endpoint)  # packets
            b.sendto(b"X", self.endpoint)  # flows
            await asyncio.sleep(0.05)
            status, _ = await self.control("stats")
            self.assertEqual((await self.reply(status))["drops"], 3)
            remote, host = await self.poll("udp")
            self.assertEqual(await network.read_packet(remote), b"one")
            self.assertEqual(await network.read_packet(remote), b"")
            host.close()
            while self.bridge.flows:
                await asyncio.sleep(0.01)
            self.assertEqual(self.bridge.pending_bytes, 0)

    async def test_udp_wake_backpressure_and_failed_wake_never_replay(self):
        await self.configure("udp")
        source = self.udp()
        with patch.object(network, "MAX_PACKETS", 2):
            source.sendto(b"one", self.endpoint)
            remote, host = await self.control("accept")
            await self.reply(remote)
            source.sendto(b"two", self.endpoint)
            source.sendto(b"overflow", self.endpoint)
            with self.assertRaises(TimeoutError):
                await asyncio.wait_for(remote.read(1), 0.08)
            self.assertEqual(self.bridge.drops, 1)
            self.assertEqual(self.bridge.pending_bytes, 6)
            host.write(b"\x01")
            self.assertEqual(await network.read_packet(remote), b"one")
            self.assertEqual(await network.read_packet(remote), b"two")
            host.close()
            async with asyncio.timeout(2):
                while self.bridge.flows:
                    await asyncio.sleep(0.01)
        source.sendto(b"failed wake", self.endpoint)
        remote, host = await self.control("accept")
        await self.reply(remote)
        host.close()
        async with asyncio.timeout(2):
            while self.bridge.flows:
                await asyncio.sleep(0.01)
        self.assertEqual(self.bridge.drops, 2)
        source.sendto(b"next wake", self.endpoint)
        remote, _ = await self.poll("udp")
        self.assertEqual(await network.read_packet(remote), b"next wake")

    async def test_udp_route_replacement_discards_pending_readings(self):
        await self.configure("udp")
        source = self.udp()
        source.sendto(b"stale", self.endpoint)
        remote, _ = await self.control("accept")
        await self.reply(remote)
        await self.configure("udp", service="replacement")
        self.assertEqual(await remote.read(), b"")
        source.sendto(b"new", self.endpoint)
        remote, _ = await self.poll("udp")
        self.assertEqual(await network.read_packet(remote), b"new")
        self.assertEqual(self.bridge.drops, 1)

    async def test_replacing_import_discards_packets_waiting_in_kernel(self):
        await self.configure("udp")
        source = self.udp()
        source.sendto(b"old", self.endpoint)
        # Replace the route in the same event-loop turn, before recvfrom.
        self.bridge.configure({self.alias: self.route | {"service": "replacement"}})
        source.sendto(b"current", self.endpoint)
        remote, _ = await self.poll("udp")
        self.assertEqual(await network.read_packet(remote), b"current")
        self.assertEqual(self.bridge.drops, 1)

    async def test_retired_udp_links_cannot_reply_to_a_new_flow(self):
        await self.configure("udp")
        source = self.udp()
        async with asyncio.timeout(3):
            for expiry in (True, False):
                with patch.object(network, "UDP_IDLE", 0.1):
                    source.sendto(b"request", self.endpoint)
                    remote, stale = await self.poll("udp")
                    self.assertEqual(await network.read_packet(remote), b"request")
                    if not expiry:
                        self.bridge.configure({self.alias: self.route | {"service": "new"}})
                    self.assertEqual(await remote.read(), b"")
                source.sendto(b"fresh", self.endpoint)
                current, host = await self.poll("udp")
                self.assertEqual(await network.read_packet(current), b"fresh")
                stale.write(frame(b"late"))
                host.write(frame(b"reply"))
                self.assertEqual(await self.loop.sock_recvfrom(source, 128), (b"reply", self.endpoint))
                host.close()
                while self.bridge.flows:
                    await asyncio.sleep(0.01)

    async def test_udp_missing_listener_and_pending_expiry(self):
        with patch.object(network, "CONNECT_TIMEOUT", 0.1):
            reader, _ = await self.control("connect", protocol="udp", port=unused_port(kind=socket.SOCK_DGRAM))
            await self.reply(reader, ok=False)
        await self.configure("udp")
        source = self.udp()
        with patch.object(network, "ACCEPT_TIMEOUT", 0.1):
            source.sendto(b"late", self.endpoint)
            await asyncio.sleep(0.2)
            self.assertEqual(self.bridge.drops, 1)
            self.assertFalse(self.bridge.pending)
            self.assertFalse(self.bridge.flows)
            self.assertFalse(self.bridge.pending_bytes)
        source.sendto(b"fresh", self.endpoint)
        reader, _ = await self.poll("udp")
        self.assertEqual(await network.read_packet(reader), b"fresh")


class Controller(unittest.TestCase):
    def test_start_replaces_checkpointed_process_and_rotates_nonces(self):
        with tempfile.TemporaryDirectory() as tmp:
            script = Path(tmp) / "network.py"
            path = Path(tmp) / "network.sock"
            script.with_name("hosts-base").write_text("127.0.0.1 localhost\n")
            endpoint = ("127.0.0.1", unused_port())
            source = Path(network.__file__).read_text()
            source = source.replace("/run/lumi/", tmp + "/").replace('"0.0.0.0"', '"127.0.0.1"')
            script.write_text(source.replace("PORT = 40587", f"PORT = {endpoint[1]}"))

            def start(tokens):
                script.with_name("network-auth").write_text(tokens)
                subprocess.run([sys.executable, "-I", script, "start"], check=True, timeout=8)
                self.assertEqual(path.stat().st_mode & 0o777, 0o600)

            def handshake(token):
                with socket.create_connection(endpoint, timeout=1) as conn:
                    conn.sendall(request("stats", client=token))
                    return conn.recv(1024)

            try:
                start("old first")
                self.assertEqual(json.loads(handshake("old"))["server"], "first")
                start("new second")
                self.assertEqual(handshake("old"), b"")
                self.assertEqual(json.loads(handshake("new"))["server"], "second")
            finally:
                if path.is_socket():
                    with socket.socket(socket.AF_UNIX) as probe:
                        probe.connect(str(path))
                        creds = probe.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
                        os.kill(struct.unpack("3i", creds)[0], signal.SIGTERM)
