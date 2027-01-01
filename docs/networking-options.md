# Should Lumi forward packets to sleeping VMs?

**Architecture review · 31 December 2026 · [SmolVM 1.46.5](../Cargo.toml)**

**Published services must see the client's source IP and port through ordinary socket APIs.** Keep Lumi as one executable with KVM access. Prefer running it as a regular user without host network administration privileges.

**Decision — extend SmolVM's userspace gateway in [Hazel's fork](https://github.com/SuddenlyHazel/smolvm).** Lumi keeps its host listeners and wakes the VM. After the service is ready, the gateway presents the original peer on the guest network interface. Private services keep their existing Iroh path. An upstream submission is a separate decision.

Lumi pins [commit `94088d70`](https://github.com/SuddenlyHazel/smolvm/commit/94088d70004550b0b49d71cea937d3549b87833d) based on SmolVM 1.46.5. See the [integration results](#integration-in-lumi) and [current routing behavior](networking.md#forwarded-host-ports).

[Compare the options](#options-for-published-services) · [Inspect the experiments](#component-tests) · [Review the decisions](#decisions-for-review)

## What should an app observe?

Suppose a laptop at `192.0.2.50:49152` connects to a PostgreSQL service on Lumi. Three requirements lead to different designs.

| Requirement | How to tell it works | Smallest change worth considering |
| --- | --- | --- |
| An operator can identify the client | Lumi can show the laptop address for this connection. | Record the peer on the host. |
| An unmodified service sees the client | PostgreSQL reports `192.0.2.50` and port `49152`. A UDP service sees the sender in `recvfrom()`. | Recreate the source address on the guest side of the relay. |
| The guest handles the client's actual packets | The guest answers the client's TCP SYN. A UDP packet reaches the guest IP stack with its source intact. | Route packets to the VM before a host socket consumes them. |

“Client” means the peer that reached Lumi. If an upstream proxy opened a fresh connection, Lumi sees that proxy. Recovering an address from farther upstream needs cooperation from that device.

## Where the original design lost the address

```text
Published TCP or UDP
client → Lumi host socket → boot-specific bridge connection → guest socket → service
         knows the peer                                      127.0.0.1

Private TCP or UDP
caller → alias on guest loopback → host Iroh endpoints → receiving bridge → service
                                   authenticated VMs      127.0.0.1
```

Originally Lumi discarded the TCP peer returned by `accept()`. It kept the UDP peer to route replies, but the receiving bridge opened a new guest loopback socket for both protocols. That made every LAN client appear local. The [TCP listener](../src/machines/ingress.rs) and [UDP listener](../src/machines/ingress/udp.rs) now pass the observed peer to the gateway.

[Private services](networking.md#how-a-private-route-is-selected) use loopback so apps can use ordinary sockets without changes to SmolVM or host routing. A private alias terminates on the caller's loopback interface, so the first connection never reaches virtio-net. The [browser proxy](../src/proxy.rs) is a separate path.

## Options for published services

| Approach | Peer seen by an ordinary guest socket | Who answers the TCP SYN? | Main cost |
| --- | --- | --- | --- |
| Keep the bridge, optionally log the peer | Loopback | Lumi host | Service cannot distinguish clients by IP. |
| Pass address metadata to a cooperating server | Loopback | Lumi host | Each server must understand the extra data. |
| Use SmolVM's native port mappings | SmolVM gateway | SmolVM host listener | Loses the client address and needs another entry point during sleep. |
| Recreate the source with a transparent proxy | Client, if binding and return routing succeed | Lumi host | Privileged guest setup and a separate connection per TCP flow. |
| Extend SmolVM's userspace gateway | Client, if the gateway models the original peer | Host for a relay, guest for routed packets | New SmolVM API or a maintained patch. |
| Route packets over a second interface or tunnel | Client | Guest | Separate ingress path, routes and wake buffer. |
| Replace the gateway with SmolVM's TAP backend | Client, if routed without source translation | Guest | Host network administration and replacement of existing gateway services. |

### Keep host sockets

**Native forwarding** is worth considering if the only goal is to stop external clients appearing local. A host listener could wake the VM and relay to a SmolVM mapping. The app would see the gateway IP. It would have to listen on the guest interface, and every client would still share one source IP.

**Metadata** works for logs and for applications that explicitly accept the [PROXY protocol](https://www.haproxy.org/download/3.0/doc/proxy-protocol.txt). A trusted listener can read the address before the application exchange. Version 2 defines UDP address formats too. Adding a header to an arbitrary database connection or a music controller's datagram changes its wire format. This would have to be opt-in.

**Transparent proxying** keeps the existing host listener. Send the observed peer with the authorized service and boot identity over Lumi's bridge. A small guest helper binds the outbound socket to that peer and captures replies locally. The service can use its normal socket API, and the client can finish connecting while the VM wakes. TCP still has two connections.

Linux supports [transparent sockets and policy routing](https://docs.kernel.org/networking/tproxy.html). Turning on TPROXY on the host alone cannot transfer an accepted TCP connection into a VM. The hard part is steering replies back to the helper inside the guest. Lumi currently [runs the bridge as UID 1000](../src/vm.rs#L107-L121). Verify guest kernel support, isolate privileged setup from app code, and test two public ports mapping the same client address and port to one guest service. Those flows may become indistinguishable after translation.

**The selected gateway extension** gives the host a handle to the running NIC. The host supplies an accepted TCP stream or a UDP conversation, the source address it observed and the authorized guest port. SmolVM matches replies by both endpoints. The server listens on its guest interface or a wildcard address. Ordinary SmolVM port mappings keep their existing behavior.

### Route the original packets

A routed design needs a stable destination during sleep, a path into the running guest and a return path through the same forwarding point. Choose the addressing model independently of the interface.

- **One host IP.** Use [destination NAT](https://netfilter.org/projects/nftables/manpage.html) to map each approved address, port and protocol to a guest. Preserve the source. Track replies so the client sees the public address it contacted. Two PostgreSQL servers need distinct public ports on that IP.
- **One address per publication.** Route a subnet to Lumi, or bridge guests onto the LAN. Both databases can use port `5432`. The host or an upstream router must keep the address reachable while the guest sleeps. A bridged design also needs someone to answer address resolution during sleep.
- **Operator-managed gateway.** Let a router or separate service own public addresses, filtering and wake coordination. It must route or tunnel packets to preserve the source. A conventional TCP reverse proxy introduces another connection. This adds an operational dependency to a single-executable installation.

There are three ways to deliver those packets to a VM.

1. **A second interface or an IP tunnel.** Leave the current NIC in place for web traffic, private services, internet policy and credentials. Add a dedicated ingress NIC or carry IP packets to a guest [TUN device](https://docs.kernel.org/networking/tuntap.html) over an authenticated channel. A tunnel needs a return route and a packet size budget. A second NIC needs launcher and checkpoint support. Neither is wired into Lumi today.
2. **A hook in the existing virtio-net stack.** Extend SmolVM to accept authorized incoming packets and divert matching guest replies before its NAT gateway sees them. This keeps one NIC. Lumi still needs a host packet source before TCP acceptance and a way to reconnect the hook after resume.
3. **SmolVM's Linux TAP attachment.** Attach the existing NIC to a preconfigured network namespace. This provides an Ethernet path into Linux networking. It also replaces the gateway Lumi relies on. The [compatibility findings below](#why-tap-is-a-larger-change) make this my last choice unless host-managed networking is itself a product goal.

For every routed option, services bound exclusively to guest loopback need a different bind address or explicit translation. Limit ingress to approved exports. In particular, keep the web server on `8080` and the bridge on `40587` private to Lumi.

## What happens on the first packet?

| Strategy | TCP while asleep | UDP while asleep |
| --- | --- | --- |
| Accept on the host, as today | The host completes the handshake. The client can still time out waiting for a greeting. | Hold the first datagram until a listener is ready. |
| Queue packets before forwarding | Hold the SYN until the service can answer. The client's connection timeout now includes wake time. | Hold a bounded number of packets per sender. A single datagram must be enough to trigger wake and delivery. |
| Wake and rely on retries | A later SYN may succeed if the client is still trying. | A one-shot event disappears. Unsuitable for the controller case. |
| Keep the VM running | No idle wake delay. A restart still interrupts service. | Useful for live music where a late event is useless. Owners can [keep a published app running between visits](hosting.md#keep-one-app-running-or-change-its-network-access). |

In the [published port tests](#integration-in-lumi), the first TCP exchange and the first UDP reply each took several seconds. A client with a shorter timeout can give up while the VM is still starting.

### Where to intercept a packet

Observing a packet is enough to trigger wake. Delivering a one-shot event also requires holding it before the host or guest can reject it. For routed traffic, I would choose the point of interception based on who owns the address.

- **Shared host IP.** Use an [nftables queue](https://netfilter.org/projects/nftables/manpage.html#lbDQ) for approved flows while the guest sleeps. Release them to normal forwarding when the service is ready. Test queue exhaustion and what happens if Lumi exits mid-wake.
- **Dedicated subnet.** Route the subnet to a host [TUN interface](https://docs.kernel.org/networking/tuntap.html). Lumi can read the first IP packet and buffer it even while the guest interface is absent. This puts Lumi on the forwarding path for every packet.
- **High packet rates.** [XDP and AF_XDP](https://docs.kernel.org/networking/af_xdp.html) can redirect selected frames to userspace at the host NIC. I would defer this until measurements justify managing interface queues and packet buffers. It still needs a guest delivery path.

Keep [approval and publication](hosting.md#forward-a-published-service) independent of the transport. Reserve a mapping before replacing a release, reject unapproved traffic before wake, share concurrent starts, honor **Stop**, and verify the release again before delivery. A routed implementation needs flow tracking to keep active VMs awake and invalidate traffic on revoke, rollback or unpublish. Preserve [bounded buffering and drop counters](networking.md#capacity-and-failure-modes).

## What the SmolVM investigation established

### Guest socket results

In three cold boots of a disposable KVM guest, the host accepted TCP and buffered one empty UDP datagram before starting the VM. A test process used the patched `smolvm-network` library and Lumi's bundled libkrun and kernel. The guest service ran as UID 1000. Outbound traffic was disabled. The host test ran as UID 1000 with KVM access inside an isolated Docker network.

| First trial | Peer observed on the host | Peer reported by Linux inside the VM |
| --- | --- | --- |
| TCP to guest port 5432 | `192.168.144.2:38448` | `getpeername()` returned `192.168.144.2:38448` |
| UDP to guest port 9000 | `192.168.144.2:59845` | `recvfrom()` returned `192.168.144.2:59845` |

The guest sent the TCP greeting first. The client received byte-identical replies to UDP datagrams of 0, 6 and 65,507 bytes. The source ports changed on each trial and matched at both ends. The client and listener shared a network namespace. The [Lumi tests](#integration-in-lumi) below cover publication and wake-up.

### Original SmolVM behavior

[Lumi selects virtio-net](../src/vm.rs#L228-L251). On Linux, [SmolVM's launcher](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/src/agent/launcher.rs#L1720-L1804) connects libkrun to the userspace gateway with a Unix socket pair. It carries [length-prefixed Ethernet frames](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/crates/smolvm-network/src/frame_stream.rs#L6-L38). The stack can [classify and divert frames before NAT](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/crates/smolvm-network/src/stack.rs#L413-L475). Its [live queues are private](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/crates/smolvm-network/src/lib.rs#L590-L603). The available [stream interceptor](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/crates/smolvm-network/src/lib.rs#L394-L406) handles outbound TCP. It cannot intercept a published port's incoming packets.

### Component tests

I tested Lumi's build of `smolvm-network` with temporary Rust programs, loopback clients, Unix sockets and a simulated NIC. Each check produced the same outcome in four runs. These early tests stopped at the frame boundary.

| Test | Observation |
| --- | --- |
| Native TCP and UDP publishing through `start_virtio_network_on` | In one run the clients used `127.0.0.1:36976` and `127.0.0.1:40316`. The guest-facing TCP SYN to port 5432 and UDP packet to port 9000 both came from `100.96.0.1:51180`. The gateway port varied between runs. |
| [Switch](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/crates/smolvm-network/src/switch.rs#L547-L555) with guest `172.18.0.2/24` | Sent three numbered UDP packets from `.3`, `192.0.2.50`, then `.3`. Only packets 1 and 3 reached the guest queue. A reply to `.3` arrived intact. The off-subnet route was `Elsewhere`. |
| [Fabric](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/crates/smolvm-network/src/fabric.rs#L6-L27) with guest `100.96.1.2` | A packet from `192.0.2.50` reached the guest queue intact. Looking up the sender returned no Fabric index. The [return classifier](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/crates/smolvm-network/src/stack.rs#L1731-L1752) only selects addresses in the Fabric guest range. |

For an external client, Switch rejects the off-subnet source on the way in. Fabric lacks a matching route on the way back. Translating the client to a local peer address would lose the address we want to preserve.

Both peer sockets disappeared when I shut down their frame queues. Lumi needs an entry point that survives suspension. Native publishing also ties [UDP mappings to the lifetime of the runtime](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/crates/smolvm-network/src/lib.rs#L616-L640).

### Why TAP is a larger change

The [namespace startup API](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/src/embedded/control.rs#L581-L606) expects a provisioned `eth0`. SmolVM [opens TAP and redirects Ethernet traffic](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/src/agent/pod_net.rs#L67-L80) with `CAP_NET_ADMIN` and `CAP_SYS_ADMIN`. Lumi would need to provision that namespace or integrate with an operator who does.

- SmolVM [rejects egress policy on this path](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/src/agent/launcher.rs#L3244-L3264) and [disables credential substitution](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/src/credentials.rs#L837-L854). Lumi [uses both](../src/vm/secrets.rs#L55-L95). The web and bridge port mappings also need a replacement.
- SmolVM rejects a namespace start for a paused machine. The [resume options](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/src/embedded/runtime.rs#L35-L44) have no namespace parameter. Reattachment after suspension needs proof or an upstream change.
- SmolVM's [other backends](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/src/network/launch.rs#L232-L251) offer no shortcut. TSI lacks published ports. Host networking binds host ports directly and [excludes port mappings and egress policy](https://github.com/smol-machines/smolvm/blob/d4e5587871817dd0c59db7391dd40b404e187c9d/src/network/launch.rs#L408-L428).

## Should private services change too?

**Keep the current Iroh transport** if the goal is external client visibility. The host already authenticates machines and [checks each import against an export](../src/machines/traffic.rs) before waking the receiver. Machine identity survives suspension independently of any IP lease.

**Use a Lumi-managed Switch peer** if private apps need ordinary IP networking. Give aliases routed addresses, direct their packets to a host peer, authorize the service, then carry packets between the machines' host-managed Iroh endpoints. The receiving side would map the caller to a private address and route replies back. This needs address allocation, packet size handling and a destination that outlives the VM. The test only proves the local peer interface.

**Use Switch or Fabric directly** if whole-network membership is the intended access model. That lets running machines exchange packets locally. Direct paths would bypass today's Iroh authentication, per-service checks and wake logic unless Lumi adds equivalent controls. An address lease would still be separate from the machine's public key.

## Decisions for review

1. **Decided — client address.** An unmodified TCP or UDP server must see the source IP and port observed by Lumi. The host can complete the TCP handshake as long as the guest socket reports the correct peer.
2. **Decided — installation.** Ship one executable and retain the current KVM requirement. Prefer a design that needs no administrator privileges on the host.
3. **Host port conflicts.** Keep the shared host IP. When a port is busy, have MCP suggest an available host port for the same service. The guest port stays fixed.

### Where ports can overlap

| Scope | Can two services use TCP port `5432`? |
| --- | --- |
| Inside one VM | Lumi [rejects duplicate exports](../src/services.rs#L104-L112) with the same protocol and port. |
| Across VMs | Yes. Each VM has its own sockets. A caller can use `orders.lumi:5432` and `reports.lumi:5432` because [each alias has a distinct loopback address](../src/services.rs#L92-L103). |
| On the host | Yes, on different host IPs. On one IP, [each protocol and listening address](../src/schema.sql#L29) can select only one publication. TCP and UDP can share a port number. |

### Proposed MCP response

> TCP port 5432 is in use on the host. Port 5433 is available. You can use it for Reports and keep PostgreSQL on port 5432 inside the VM.

The agent can request the suggested mapping if the client can use a different port. Only the host destination changes. The client's source port and the database's listening port stay the same.

Today, [Pi stages the request](development.md#use-the-project-mcp-server) and the host checks it after saving the edit. To give the agent an answer in the same turn, `request_port` would ask the host to check availability on the configured **Auto accept** address. If an operator chooses the address during manual review, show alternatives there.

A suggestion is provisional. Apply the usual approval policy and recheck availability when binding the socket. If another process has taken the suggested port, offer a fresh choice.

### Integration in Lumi

Lumi runs each VM in a detached process. The [VM worker](../src/vm.rs) requests an endpoint from the machine’s private control socket after boot or resume. The two host processes authenticate the connection before exchanging the client address or application bytes. The credentials stay outside the guest. Lumi owns the public sockets and cancels their flows on revocation or replacement. SmolVM retires the endpoint when the virtual network interface stops.

The [publication test](../web/tests/ingress.spec.ts) ran with KVM as UID 1000, all Linux capabilities dropped and guest internet access off. In one debug run, the first TCP exchange after restarting Lumi took 4.98 seconds. The first UDP reply after idle suspension took 4.36 seconds. Two clients waking the same VM over UDP after another restart got replies in 4.96 seconds. These observations include startup.

With SmolVM fork revision `94088d70`, a client in a separate network namespace triggered both wake-ups on `192.168.160.2:46381`. The app used ordinary Node.js sockets to report the peer.

| Trigger | Client socket | Peer reported by the app |
| --- | --- | --- |
| TCP after Lumi restarted | `192.168.160.3:54214` | `192.168.160.3:54214` |
| First UDP packet after idle suspension | `192.168.160.3:58844` | `192.168.160.3:58844` |

The TCP server sent its greeting first and returned a reply after the client closed its write side. Empty, 4-byte and 65,507-byte UDP datagrams came back intact.

The [gateway path](networking.md#forwarded-host-ports) supports off-link IPv4 unicast. The guest service must listen on the VM interface or `0.0.0.0`. Host loopback traffic takes a separate path because Linux routes it locally. The host still terminates TCP, so this design preserves the peer address without forwarding the original SYN.
