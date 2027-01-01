# How Lumi routes traffic to sleeping VMs

A suspended VM can’t accept a connection. Lumi keeps the first point of contact outside the receiving VM, where the host can decide whether to wake it. For a private service, the caller’s guest bridge accepts the connection. For a forwarded port, the host owns the listening socket.

| Caller | Entry point | How traffic reaches the destination |
| --- | --- | --- |
| Another Lumi VM | A local `<alias>.lumi` socket in the calling VM | Two host-managed Iroh endpoints carry traffic between guest bridges over QUIC. |
| An external TCP or UDP client | A host IPv4 address and port assigned to a published service | SmolVM delivers LAN traffic through the VM’s network interface with the client’s IP and port. |
| A browser opening an app | Lumi’s [web proxy](../src/proxy.rs) | The proxy checks access to the app and forwards web traffic to its server on guest port `8080`. |

[![A meter calls a monitor through a local alias. The host connects their guest bridges through two Iroh endpoints.](assets/network.svg)](assets/network.svg)

## Opening an app in a browser

In [hosted mode](hosting.md#share-lumi-over-https) the reverse proxy handles TLS for the studio and a wildcard app domain. Lumi checks the proxy peer, hostname, browser origin and session before opening the app’s VM. A browser following a shared link can sign in through the studio and return to the same app, path and query. A fetch request without an app session gets an authorization error.

The browser uses HTTPS and secure WebSockets. Lumi connects to the guest web server over a host-managed HTTP socket. The server receives the public Host and scheme. This path is separate from Iroh service calls and [forwarded ports](#forwarded-host-ports).

## Machine identity and endpoint lifetime

A [machine ID](../src/identity.rs) is the machine’s Iroh public key encoded as 52 lowercase Base32 characters. It fits in one DNS label. The draft, its publication, and each fork have distinct key pairs. Publishing an update reuses the published machine’s identity.

The host stores private keys in the workspace’s `bus-keys/` directory, outside the guest disks. A sleeping machine can release its Iroh socket. On the first incoming private connection, the host reopens the endpoint with the saved key. Concurrent callers share that endpoint while the VM resumes.

This arrangement lets Lumi authenticate the destination before spending resources on a guest boot. It also puts the host inside the trust boundary. The host holds both keys and terminates both ends of QUIC. Moving a VM disk alone would leave its identity and routing metadata behind.

## How a private route is selected

Suppose a meter sends a datagram to `sensor.lumi:19000`. The meter’s [import](apps.md#declare-services-in-lumijson) names a project, a service called `readings`, and UDP. The monitor’s export supplies the destination port. Only the meter sees the alias and local port.

1. **Discovery.** Pi calls [`discover_services`](development.md#use-the-project-mcp-server) to list the owner’s other drafts and their exports. Lumi indexes declarations from each accepted Git version in [SQLite](../src/schema.sql). Listing exports leaves the provider VM asleep.
2. **Connection.** The [guest bridge](../guest/network.py) maps the alias to a loopback address in the meter’s hosts file. On the first packet it reports the alias and protocol through a [host-initiated connection](../src/network/link.rs) to guest port `40587`. The host identifies the caller from the attachment established for that boot.
3. **Authorization.** [`resolve_service`](../src/services.rs) reads the caller’s import and the receiver’s export in one database snapshot. The owner, environment, service name, and protocol must match. The guest cannot supply an arbitrary destination address.
4. **Delivery.** The [VM manager](../src/machines/traffic.rs) establishes the Iroh connection, acquires a lease on the receiver, and resolves the route again. If the machine or port changed during startup, it fails the connection. A slow boot therefore cannot redirect an in-flight request to a newly selected port.

Imports always store the draft project ID. A draft caller reaches the target draft. A published caller reaches that project’s active publication. If the monitor is unpublished, the published meter loses its route even if the draft is running. Without sign-in, local drafts share one owner.

## What travels over QUIC

The [Iroh transport](../src/network/transport.rs) binds to IPv4 loopback, disables relays, and negotiates `lumi/network/1`. The host supplies both endpoint addresses. Private services work with guest internet access disabled.

| Application traffic | Transport between the host’s Iroh endpoints |
| --- | --- |
| TCP connection | One bidirectional QUIC stream. An initial control byte makes the stream visible to the receiver so a server can send its greeting first. Either side can finish writing and continue reading. |
| UDP conversation | One QUIC connection per conversation. Each packet uses a QUIC datagram when it fits. Larger packets travel whole on individual unidirectional streams. |

The host-to-guest links use TCP. Each UDP payload on those links carries a two-byte length so empty packets and binary data retain their boundaries. The receiving bridge opens a separate UDP socket for each conversation. Two VMs using the same source port can therefore receive independent replies.

## Forwarded host ports

An external client has no Lumi machine identity. Its destination socket selects the published service. The [host listener](../src/machines/ingress.rs) survives suspension and holds the accepted TCP connection or buffers incoming UDP packets while the VM wakes.

The operator can [approve requests individually or automatically](hosting.md#automatically-accept-new-requests). Both paths bind approval to the project, service name, protocol, and guest port. A [forwarding file](hosting.md#configure-a-forwarding-file) instead follows the named service across guest port changes. Publication reserves the required sockets before stopping the previous release. A bind conflict leaves that release serving traffic.

**Listen on `0.0.0.0` inside the VM** to accept LAN traffic. The host still binds only the approved IPv4 address and port. The [guest bridge](../guest/network.py) checks the kernel’s socket table so a slow service can start without receiving a probe. The [host](../src/network/link.rs) then sends the original client address and the guest port to SmolVM’s userspace gateway over a private channel for that boot.

The host answers the client’s TCP handshake. SmolVM opens a second connection through the virtual network interface with the same source IP and port. Lumi waits for the guest handshake before forwarding bytes in either direction. If the guest refuses the connection, Lumi resets the client socket.

For UDP, the gateway delivers each datagram with its original sender and directs matching replies back through the host listener. A service can read the peer with ordinary socket APIs. If a proxy connects to Lumi, the service sees the proxy.

Linux routes `127.0.0.0/8` inside each machine. For local clients the guest bridge binds the same loopback IP and source port before connecting to the service. A conflicting binding fails the connection. The gateway also rejects link-local clients and addresses on the guest’s own network, normally `100.96.0.0/30`. Lumi never substitutes a loopback peer for a remote client.

## Wake-up and suspension

A TCP connection or the first UDP datagram can wake a suspended VM. Resolving an alias, listing services, and inspecting **Network** leave it asleep. An explicit **Stop** blocks traffic-triggered startup. The [VM pool](../src/machines.rs) rejects opens queued before a stop even if the machine has since restarted.

A lease keeps a VM awake while a flow uses it. A private TCP connection holds leases on both VMs until it closes. A UDP conversation expires after 15 seconds without application traffic. The normal idle timer then determines when the VM can suspend.

A successful TCP handshake with the caller’s bridge only proves that the bridge accepted the connection. Lumi allows up to 48 seconds for private route setup, including wake-up and revalidation. The receiving bridge then waits up to 20 seconds for the service. For UDP it checks the guest socket table because a successful UDP `connect` cannot establish whether a process is listening.

## Capacity and failure modes

- Private and forwarded connections share 64 slots per VM and 512 on the host. Each TCP connection or UDP conversation uses one host slot and one slot on each participating VM. At capacity, new TCP connections fail and UDP packets can drop.
- During startup, the [sending bridge](../guest/network.py) buffers up to 32 packets per UDP conversation and 4 MiB across conversations. [Host ingress](../src/machines/ingress/udp.rs) applies the same packet limit per sender and shares 4 MiB across a publication’s listeners.
- UDP supports unicast payloads up to 65,507 bytes. Packets can arrive late, out of order, or never arrive. Lumi has no durable queue or replay after restart. Applications that retry writes need a way to recognize duplicates.

For a live deployment, [inspect connections and packet drops](hosting.md#check-a-connection). To reproduce the routing and wake-up tests, follow the [private service trace](development.md#trace-a-connection-between-apps) or the [host ingress trace](development.md#trace-a-connection-from-outside-lumi).

The [networking architecture review](networking-options.md) compares ways to preserve client addresses and deliver packets to sleeping VMs.
