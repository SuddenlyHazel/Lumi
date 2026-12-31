"""Expose declared imports on guest loopback and relay them over host-initiated links.

The host authenticates and routes each flow. One TCP link carries one connection
or one UDP conversation. TCP bytes follow the JSON greeting immediately. The
host releases the first queued UDP packet with a ready byte when the export
is bound. Each datagram has a big-endian two-byte length, including empty ones.
"""
import asyncio
import fcntl
import hashlib
import hmac
import ipaddress
import json
import os
from pathlib import Path
import re
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile

AUTH = Path(__file__).with_name("network-auth")
BASE = Path(__file__).with_name("hosts-base")
HOSTS = Path("/run/lumi/hosts")
CONTROL = Path("/run/lumi/network.sock")
PORT = 40587
HEADER_LIMIT = 128 * 1024
ACCEPT_TIMEOUT = 12
CONNECT_TIMEOUT = 20
WAKE_TIMEOUT = 75
# The host expires idle conversations promptly. This local deadline also
# reclaims orphaned links if a VM resumes with a stale TCP connection.
UDP_IDLE = 90
MAX_FLOWS = 64
MAX_PACKETS = 32
MAX_PENDING_BYTES = 4 * 1024 * 1024
MAX_PAYLOAD = 65507


def address(alias):
    # Keep aliases stable across configuration edits and cold boots. Avoid
    # 127.0/16, which also contains the guest's regular loopback services.
    if not re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", alias):
        raise ValueError("Invalid import alias")
    a, b, c = hashlib.sha256(alias.encode()).digest()[:3]
    return f"127.{a or 1}.{b}.{c}"


def validate(protocol, port):
    if protocol not in ("tcp", "udp") or type(port) is not int:
        raise ValueError("Invalid service")
    if not 1024 <= port <= 65535 or port in (8080, PORT):
        raise ValueError("Reserved port")


def write_hosts(aliases):
    # boot.sh supplies the guest's original resolver entries and a writable
    # directory. Replace the file atomically so libc always sees a whole list.
    with tempfile.NamedTemporaryFile(dir=HOSTS.parent, delete=False) as output:
        path = Path(output.name)
        try:
            output.write(BASE.read_bytes().rstrip(b"\n") + b"\n")
            for alias in sorted(aliases):
                output.write(f"{address(alias)} {alias}.lumi\n".encode())
            output.close()
            path.replace(HOSTS)
        finally:
            path.unlink(missing_ok=True)


def listening(protocol, port, address):
    # Wait for a real IPv4 listener without sending a probe. Probing would
    # create an extra connection or deliver a spurious datagram to the app.
    ip = int.from_bytes(socket.inet_aton(address), sys.byteorder)
    addresses = {f"{ip:08X}:{port:04X}", f"00000000:{port:04X}"}
    state = "0A" if protocol == "tcp" else "07"
    with open(f"/proc/net/{protocol}", encoding="ascii") as table:
        return any(row[1] in addresses and row[3] == state
                   for row in map(str.split, table) if len(row) >= 4)


def loopback_peer(peer):
    if peer is None:
        return None
    if not (isinstance(peer, list) and len(peer) == 2
            and isinstance(peer[0], str) and ipaddress.IPv4Address(peer[0]).is_loopback
            and type(peer[1]) is int and 0 < peer[1] <= 65535):
        raise ValueError("Invalid loopback peer")
    return tuple(peer)


async def copy(reader, writer):
    while data := await reader.read(65536):
        writer.write(data)
        await writer.drain()
    # The caller may have finished an upload and still need a reply.
    writer.write_eof()


def reset_on_close(sock):
    # TCP normally drains queued bytes and sends FIN even after transport.abort().
    # A peer reading to EOF would treat a truncated upload as complete.
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
    except OSError:
        pass  # The other side may have already reset this socket.


def abort(writer):
    if not writer.is_closing():
        reset_on_close(writer.get_extra_info("socket"))
        writer.transport.abort()


async def relay_tcp(reader, writer, local):
    app, upstream = local
    complete = False
    try:
        async with asyncio.TaskGroup() as group:
            group.create_task(copy(reader, upstream))
            group.create_task(copy(app, writer))
        complete = True
    except* OSError:
        pass
    finally:
        if complete:
            upstream.close()
        else:
            abort(upstream)
            abort(writer)


async def read_packet(reader):
    size = int.from_bytes(await reader.readexactly(2), "big")
    if size > MAX_PAYLOAD:
        raise ValueError("Oversized datagram")
    return await reader.readexactly(size)


class Bridge:
    def __init__(self, client, server):
        self.client = client
        self.server = server
        self.imports = {}
        self.pending = {}
        self.ready = asyncio.Event()
        self.flows = 0
        self.pending_bytes = 0
        self.drops = 0

    def configure(self, imports):
        if not isinstance(imports, dict) or len(imports) > 128:
            raise ValueError("Invalid imports")
        # Bind every new socket before replacing any live routes. A failed
        # bind leaves the previous listeners, connections and hosts intact.
        updated = {}
        addresses = set()
        try:
            for alias, spec in imports.items():
                ip = address(alias)
                if ip in addresses or not isinstance(spec, dict):
                    raise ValueError("Conflicting import")
                addresses.add(ip)
                protocol, port = spec.get("protocol"), spec.get("port")
                validate(protocol, port)
                current = self.imports.get(alias)
                if current and current.binding == (protocol, port):
                    updated[alias] = current
                else:
                    updated[alias] = Listener(self, alias, spec)
            write_hosts(imports)
        except Exception:
            for alias, listener in updated.items():
                if listener is not self.imports.get(alias):
                    listener.close()
            raise
        for alias, listener in self.imports.items():
            if listener is not updated.get(alias):
                listener.close()
            elif listener.spec != imports[alias]:
                listener.cancel()
                listener.discard_waiting()
                listener.spec = imports[alias]
        self.imports = updated

    def close(self):
        for listener in self.imports.values():
            listener.close()
        self.imports.clear()

    def reply(self, writer, **fields):
        writer.write(json.dumps({"server": self.server, "ok": True, **fields}).encode() + b"\n")

    async def accept(self, reader, writer):
        # A long poll must disappear when the host disconnects. Never let a
        # stale accept consume a new connection, even if data is already queued.
        async def available():
            while not self.pending:
                self.ready.clear()
                await self.ready.wait()

        while not reader.at_eof() and not writer.is_closing():
            if self.pending:
                offer = next(iter(self.pending))
                self.pending.pop(offer)
                if not offer.done():
                    offer.set_result((reader, writer))
                    return True
                continue
            closed = asyncio.create_task(reader.read(1))
            waiting = asyncio.create_task(available())
            try:
                await asyncio.wait((closed, waiting), return_when=asyncio.FIRST_COMPLETED)
            finally:
                closed.cancel()
                waiting.cancel()
                await asyncio.gather(closed, waiting, return_exceptions=True)
            if not closed.cancelled():
                break
        return False

    async def ready_for_ingress(self, reader, writer, protocol, port):
        """The gateway delivers the bytes on this same network interface."""
        validate(protocol, port)
        address = writer.get_extra_info("sockname")[0]
        async with asyncio.timeout(CONNECT_TIMEOUT):
            while not reader.at_eof():
                if listening(protocol, port, address):
                    self.reply(writer)
                    return
                await asyncio.sleep(0.05)

    async def connect(self, reader, writer, protocol, port, peer=None):
        """Wait for the destination service and use the first successful socket."""
        validate(protocol, port)
        target = ("127.0.0.1", port)
        # Linux can connect a TCP socket to itself before the service starts.
        # An identical local endpoint would also occupy the service's port.
        if peer == target:
            raise ValueError("Loopback client and service have the same address and port")
        async with asyncio.timeout(CONNECT_TIMEOUT):
            while not reader.at_eof():
                if protocol == "tcp":
                    try:
                        local = await asyncio.open_connection(*target, local_addr=peer)
                        break
                    except ConnectionRefusedError:
                        pass
                elif listening(protocol, port, target[0]):
                    break
                await asyncio.sleep(0.05)
            else:
                return
        if protocol == "tcp":
            self.reply(writer)
            await relay_tcp(reader, writer, local)
        else:
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
                sock.setblocking(False)
                if peer:
                    sock.bind(peer)
                sock.connect(target)
                self.reply(writer)
                await self.relay_udp(reader, writer, sock)

    async def relay_udp(self, reader, writer, sock, peer=None, packets=None):
        """Share one socket per import, or use a connected socket per export."""
        loop = asyncio.get_running_loop()
        flow = asyncio.current_task()

        async def to_guest():
            while True:
                packet = await read_packet(reader)
                # A route swap cancels the parent before TaskGroup has a
                # chance to cancel its children. Don't send a late reply.
                if flow.cancelling():
                    self.drops += 1
                    return
                idle.reschedule(loop.time() + UDP_IDLE)
                # asyncio's datagram transport discards empty datagrams.
                try:
                    if peer is None:
                        sock.send(packet)
                    else:
                        sock.sendto(packet, peer)
                except BlockingIOError:
                    self.drops += 1

        async def to_host():
            while True:
                if packets is None:
                    packet = await loop.sock_recv(sock, 65535)
                else:
                    packet = await packets.get()
                    self.pending_bytes -= len(packet)
                if flow.cancelling():
                    self.drops += 1
                    return
                idle.reschedule(loop.time() + UDP_IDLE)
                writer.write(len(packet).to_bytes(2, "big") + packet)
                await writer.drain()

        try:
            async with asyncio.timeout(UDP_IDLE) as idle, asyncio.TaskGroup() as group:
                group.create_task(to_guest())
                group.create_task(to_host())
        except* (OSError, EOFError, ValueError, TimeoutError):
            pass

    async def from_host(self, reader, writer):
        try:
            async with asyncio.timeout(4):
                line = await reader.readline()
                if not line.endswith(b"\n"):
                    return
                hello = json.loads(line)
                if not isinstance(hello, dict) or not isinstance(hello.get("client"), str):
                    return
                if not hmac.compare_digest(hello["client"].encode(), self.client):
                    return
            try:
                op = hello.get("op")
                if op == "accept":
                    if await self.accept(reader, writer):
                        writer = None  # The import now owns the connection.
                elif op == "connect":
                    await self.connect(reader, writer, hello.get("protocol"), hello.get("port"),
                                       loopback_peer(hello.get("peer")))
                elif op == "ready":
                    await self.ready_for_ingress(reader, writer, hello.get("protocol"), hello.get("port"))
                elif op == "configure":
                    self.configure(hello.get("imports"))
                    self.reply(writer)
                elif op == "stats":
                    self.reply(writer, drops=self.drops)
                else:
                    raise ValueError("Unknown operation")
            except (ValueError, OSError):
                self.reply(writer, ok=False, error="Service unavailable")
        except (OSError, ValueError, RecursionError):
            pass
        finally:
            if writer:
                writer.close()


class Listener:
    """One named import with a bounded collection of local callers."""
    def __init__(self, bridge, alias, spec):
        self.bridge = bridge
        self.alias = alias
        self.spec = spec
        self.binding = spec["protocol"], spec["port"]
        self.jobs = set()
        self.peers = {}
        self.draining = False
        self.tcp = spec["protocol"] == "tcp"
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM if self.tcp else socket.SOCK_DGRAM)
        try:
            self.sock.setblocking(False)
            if self.tcp:
                self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            self.sock.bind((address(alias), spec["port"]))
            if self.tcp:
                self.sock.listen(MAX_FLOWS)
            asyncio.get_running_loop().add_reader(self.sock, self.incoming)
        except Exception:
            self.sock.close()
            raise

    def discard_waiting(self):
        # Reusing a bound socket for a different destination also reuses its
        # kernel queue. Discard those callers in batches so a busy sender
        # can't block configuration or route old requests to the new app.
        if self.sock.fileno() < 0:
            return
        self.draining = True
        try:
            for _ in range(128):
                if self.tcp:
                    conn, _ = self.sock.accept()
                    reset_on_close(conn)
                    conn.close()
                else:
                    self.sock.recvfrom(1)
                    self.bridge.drops += 1
        except BlockingIOError:
            self.draining = False
            return
        asyncio.get_running_loop().call_soon(self.discard_waiting)

    def incoming(self):
        if self.draining:
            return
        try:
            if self.tcp:
                conn, _ = self.sock.accept()
                conn.setblocking(False)
                if self.bridge.flows >= MAX_FLOWS:
                    reset_on_close(conn)
                    conn.close()
                    return
                self.start(conn=conn)
            else:
                packet, peer = self.sock.recvfrom(65535)
                queue = self.peers.get(peer)
                if (self.bridge.pending_bytes + len(packet) > MAX_PENDING_BYTES
                        or (queue is None and self.bridge.flows >= MAX_FLOWS)
                        or (queue is not None and queue.full())):
                    self.bridge.drops += 1
                    return
                if queue is None:
                    self.peers[peer] = queue = asyncio.Queue(MAX_PACKETS)
                    self.start(peer=peer, packets=queue)
                self.bridge.pending_bytes += len(packet)
                queue.put_nowait(packet)
        except BlockingIOError:
            pass

    def start(self, conn=None, peer=None, packets=None):
        async def run():
            nonlocal conn
            if conn is None:
                await self.forward(None, peer, packets)
            else:
                app, upstream = await asyncio.open_connection(sock=conn)
                conn = None  # The transport owns it until buffered writes drain.
                try:
                    await self.forward((app, upstream), None, None)
                finally:
                    # relay_tcp closes the socket on success. A timeout or
                    # cancellation before handoff must also signal failure.
                    abort(upstream)

        def release(task):
            self.jobs.discard(task)
            self.bridge.flows -= 1
            if conn is not None:
                reset_on_close(conn)
                conn.close()
            if packets is not None:
                if self.peers.get(peer) is packets:
                    del self.peers[peer]
                while not packets.empty():
                    self.bridge.pending_bytes -= len(packets.get_nowait())
                    self.bridge.drops += 1

        self.bridge.flows += 1
        task = asyncio.create_task(run())
        self.jobs.add(task)
        task.add_done_callback(release)

    async def forward(self, local, peer, packets):
        offer = asyncio.get_running_loop().create_future()
        self.bridge.pending[offer] = None
        self.bridge.ready.set()
        try:
            async with asyncio.timeout(ACCEPT_TIMEOUT):
                reader, writer = await offer
            self.bridge.reply(writer, alias=self.alias, protocol=self.spec["protocol"])
            if local is None:
                # Leave packets in the bounded queue until the destination
                # has woken and bound its port. A closed link discards them.
                async with asyncio.timeout(WAKE_TIMEOUT):
                    if await reader.read(1) != b"\x01":
                        return
                await self.bridge.relay_udp(reader, writer, self.sock, peer, packets)
            else:
                await relay_tcp(reader, writer, local)
        except OSError:
            pass
        finally:
            self.bridge.pending.pop(offer, None)
            if offer.done() and not offer.cancelled():
                offer.result()[1].close()

    def cancel(self):
        for task in self.jobs:
            task.cancel()
        self.peers.clear()

    def close(self):
        self.cancel()
        asyncio.get_running_loop().remove_reader(self.sock)
        self.sock.close()


async def run():
    client, server = AUTH.read_bytes().split()
    bridge = Bridge(client, server.decode("ascii"))
    os.umask(0o177)
    write_hosts({})
    async with await asyncio.start_server(bridge.from_host, "0.0.0.0", PORT, limit=HEADER_LIMIT):
        async with await asyncio.start_unix_server(lambda _, w: w.close(), CONTROL) as control:
            print("ready", flush=True)
            await control.serve_forever()


def start():
    command = [sys.executable, "-I", __file__, "run"]
    # A checkpoint can include a bridge with obsolete nonces. Verify its live
    # PID through the Unix socket before replacing it. PID files may be stale.
    with socket.socket(socket.AF_UNIX) as probe:
        probe.settimeout(1)
        try:
            probe.connect(str(CONTROL))
        except (FileNotFoundError, ConnectionRefusedError):
            pass
        else:
            credentials = probe.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
            pid, _, _ = struct.unpack("3i", credentials)
            process = os.pidfd_open(pid)
            try:
                args = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")[:-1]
                if args != list(map(os.fsencode, command)):
                    raise RuntimeError("Another process is using Lumi's network socket")
                signal.pidfd_send_signal(process, signal.SIGTERM)
                if not select.select([process], [], [], 2)[0]:
                    raise RuntimeError("Previous Lumi network bridge did not stop")
            finally:
                os.close(process)
    child = subprocess.Popen(command, start_new_session=True, stdin=subprocess.DEVNULL,
                             stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    with child.stdout as output:
        if select.select([output], [], [], 4)[0] and output.readline() == b"ready\n":
            return
    child.kill()
    child.wait()
    raise RuntimeError("Lumi network bridge did not start")


if __name__ == "__main__":
    if sys.argv[1:] == ["run"]:
        asyncio.run(run())
    elif sys.argv[1:] == ["start"]:
        with open(__file__, "rb") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            start()
    else:
        sys.exit("Usage: network.py start|run")
