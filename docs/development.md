# Build and test Lumi

Build Lumi on Linux to change the studio, the service that runs it, or the tools inside each project. If you’re writing code for an app, see [app storage and servers](apps.md).

## Build Lumi from source

A release build produces one `lumi` executable. Docker assembles the project tools during a clean build. You can run the release without Docker.

[Cargo.toml](../Cargo.toml) pins a [SmolVM fork](networking-options.md#integration-in-lumi) for TCP and UDP client addresses. The [VM bundle](../scripts/prepare-vm) still uses the upstream 1.46.5 kernel, guest agent and libkrun. Cargo fetches the Rust code directly from the fork.

Install the following tools on x86-64 Linux.

| Build step | Requirements |
| --- | --- |
| Compile Lumi | rustup, Git, Make, a C/C++ toolchain, CMake, binutils, and pkg-config |
| Build the studio | npm and Node.js (22.13 or newer in the 22 series, or 24 and later) |
| Package the project tools | Docker, curl, GNU tar, gzip, and zstd |

1. Run `make release` in the repository root.
2. Copy `target/release/lumi` to a directory outside `target/`. Lumi uses its own executable to start each virtual machine (VM). Rebuilding can replace the executable in `target/`.
3. [Start Lumi](../README.md#start-lumi) from the new directory. To run apps, the service needs access to Linux’s Kernel-based Virtual Machine (KVM) device at `/dev/kvm`.

## Run a development workspace

Run `make run` from the repository root to build Lumi and open `.lumi`. Set `LUMI_DATA_DIR` to use another directory.

Use the matching executable for older workspaces, including those with UUID machine IDs or the earlier message bus. This build replaces the Python and Node messaging helpers with [TCP and UDP services](networking.md). It has no delivery queue or retry API for old events. Keep the previous workspace intact and try this build in a fresh directory on an available port.

```sh
make build
./target/debug/lumi --data-dir .lumi-network serve --port 0
```

For studio changes that don’t require a VM, this command starts Lumi without the VM runtime.

```sh
./scripts/cargo run --locked --no-default-features -- serve
```

The studio-only build can [read saved versions](#inspect-a-saved-version) from a stopped or suspended VM. It serves a sandboxed static preview from the latest accepted Git commit. Use the full build for a live app server, Pi edits, or restores.

## Test your changes

Run `make browsers` once to install Chromium, then run `make verify`. Choose additional checks based on what you changed.

| Command | What it checks |
| --- | --- |
| `make verify` | Formatting, lint rules, types, Rust, Python, and Pi tests, and browser flows including connections and account isolation |
| `./scripts/cargo test --locked --no-default-features` | The studio and storage build without the VM runtime |
| `make test-pi` | Session recovery, chat import, and connection requests with simulated model responses |
| `make smoke` | Project tools, Chromium, Pi, checkpoint recovery, fork isolation, publication and release restart in temporary offline VMs |
| `make test-artifacts` | [Pi builds a Rust counter with SQLite](../web/tests/artifacts.spec.ts), publishes a binary and a folder, updates the app and republishes an older version. Requires KVM and access to Debian mirrors. |
| `make test-deployments` | [Deployment tests](../web/tests/deployments.spec.ts) with real VMs, including failure recovery and rollback. Requires KVM. |
| `make test-packages` | [Pi installs Lua and its development headers](../web/tests/packages.spec.ts) in a temporary draft, links a C program, publishes and checks access after disabling the network and extended privileges. Requires KVM and access to Debian mirrors. |
| `make test-vm` | Storage, WebSockets, suspension, recovery, app identity, [TCP and UDP between VMs](../web/tests/network.spec.ts), connection access, [live edits, undo, forks](../web/tests/direct.spec.ts), and [publishing across accounts](../web/tests/published.spec.ts) without an OpenAI key |
| `make guest` | The project toolchain image in Docker |

The [lifecycle test](../web/tests/lifecycle.spec.ts) in `make test-vm` runs two offline apps. It checks that a 55-second handler finishes with an eight-second idle timeout, rotating a key preserves wake-up, and closing a tab during startup leaves one running VM. It also crashes a server after a write to check for duplicates and shuts Lumi down with a browser stream still open.

The [service supervision test](../web/tests/services.spec.ts) bundles a test-only Aedes broker from the locked web dependencies. Two MQTT clients exchange a retained reading through a loopback forward. It checks crash recovery, retry limits, owner access, VM capacity, sleep, failed updates and unpublishing. The broker accepts test commands that deliberately crash it. Keep this fixture in a disposable workspace. After `make build`, run just this scenario with `cd web && LUMI_KVM_TEST=1 ./node_modules/.bin/playwright test tests/services.spec.ts`. For quick process and timing checks without KVM, run `python3 -B -m unittest discover -s guest -p test_supervision.py` on Linux with Python 3.11 or newer.

The [offline repository tests](../src/repository/offline/tests.rs) use Git and `mkfs.ext4` from `e2fsprogs` to build temporary disk images. They compare reads with Git before and after packing the repository. The installed Lumi executable reads those images directly, without a host Git process or a filesystem mount.

`make test-vm` runs one test at a time by default. On a host with enough memory and scratch space for two independent sets of VMs, run `make test-vm KVM_WORKERS=2`. Playwright saves failed VM test traces in `target/vm-results/`.

The Pi tests need Node.js 22.19 or later. The [code update tests](../guest/test_project.py) need Python 3, Git, and npm. The VM tests need read and write access to `/dev/kvm`. Point `TMPDIR` at a local disk with space for [memory checkpoints](hosting.md#memory-and-disk-use).

To test credential injection, follow the command in [the HTTPS test](../tests/connection_vm.py) after `make build`. It runs a local service in a private network and uses a temporary key. The service checks the actual header it receives. The test also checks what the app sees when the service echoes that header back.

The [sign-in tests](../web/tests/auth.spec.ts) use a [local OpenID Connect provider](../web/tests/oidc-fixture.ts) with two test accounts. Run them against the debug build. Only debug builds accept an HTTP issuer at `127.0.0.1`. Release builds require an HTTPS issuer.

The [hosted sign-in test](../web/tests/hosted.spec.ts) uses OpenSSL to issue a disposable certificate, pins its public key in a temporary Chromium session and routes the studio and wildcard app hosts to a local reverse proxy. Run it with `cd web && ./node_modules/.bin/playwright test tests/hosted.spec.ts` after building the debug binary. It needs no external DNS records or identity provider.

Run minimal and full builds separately. Cargo writes both binaries to the same path, and VM tests start new workers from that path throughout the run. Choose an SSD for `TMPDIR` with room for several guest disks and checkpoint copies.

## Check Rust dependencies

Run `make deps` from the Lumi directory to check for security advisories and available updates. Both checks use the network and run separately from `make verify`. To run everything together, use `make verify deps`.

Install the two Cargo commands once with `cargo install --locked cargo-audit cargo-outdated`. They are developer tools and stay out of the Lumi executable.

| Command | What to look for |
| --- | --- |
| `make audit` | [RustSec](https://rustsec.org/) advisories for direct and transitive dependencies in `Cargo.lock`. Known vulnerabilities fail the check. Unmaintained crates produce warnings. |
| `make outdated` | [cargo-outdated](https://github.com/kbknapp/cargo-outdated) compares direct dependencies with newer releases. `Compat` shows updates allowed by the current manifest. `Latest` can require changes to the manifest or code. Available updates alone do not fail the check. |

To trace a warning back to a direct dependency, run `./scripts/cargo tree --invert <crate>` with the crate name from the report.

## Identify a VM in the host

A VM’s [machine ID](../src/identity.rs) is the public key of its host-managed Iroh endpoint. Lumi writes it as 52 lowercase Base32 characters without padding. The full key fits in a single DNS label. You can take the ID from `http://<id>.localhost:7842/` and use it directly in the studio API or the [VM worker](../src/vm.rs). SmolVM names the machine `lumi-<id>`.

Lumi creates a keypair when you create a draft, fork a draft or publish for the first time. The host saves the private key in `bus-keys/<id>.key` before committing the new ID to SQLite. Updating or reopening a publication reuses its original key. Each VM boot gets fresh credentials for the host’s connection to its network bridge. A connection left over from an earlier boot cannot stand in for that bridge.

In [`machines.rs`](../src/machines.rs), the host’s `Pool` keeps one `Unit` per VM. The same `Unit` and locks survive a VM restart. Its `Live` state holds the VM settings and, while the VM is registered, the current boot’s `Running` handles. When Lumi itself restarts, it [rebuilds the registry](../src/machines/storage.rs) using workspace records and the `Preferences` saved in `lifecycle/<id>.json`.

The app server runs inside the VM and listens on port `8080`. If it exits, the VM can keep running. When diagnosing a failed preview, check the [app server log](hosting.md#find-a-failed-request) even if the VM shows as active.

## Trace an app request

Start with the [error ID and host logs](hosting.md#find-a-failed-request). To check the trace export locally, run `./scripts/cargo test --locked --test telemetry`. It starts a temporary workspace and a loopback collector, checks that the browser, logs and exported spans agree on the trace ID, and checks that private request values stay out of both outputs.

The [studio](../web/src/Builder.svelte) uses separate routes for app traffic and chat. The [architecture diagram](README.md#where-your-app-runs) shows where the two routes lead.

| Request | Code to inspect |
| --- | --- |
| Sign in | The [OpenID Connect client](../src/oidc.rs) verifies the identity token. The [host](../src/auth.rs) creates a session and checks ownership on project requests. |
| Start a VM | The [VM manager](../src/machines.rs) finishes startup or cleanup even if the browser disconnects. The [worker protocol](../src/vm/protocol.rs) defines the commands and the reply containing the forwarded app port and the network bridge route. |
| Open the app | After sign-in, the [host](../src/auth/app.rs) issues a one-use ticket for the owner’s preview or an active published app. The [proxy](../src/proxy.rs) checks the resulting app session before forwarding requests or WebSockets to the [app server](../guest/serve.py) inside the VM. |
| Inspect a version | The [History dialog](../web/src/VersionsDialog.svelte) lists saved versions and requests a [Git comparison](#inspect-a-saved-version) when you select one. |
| Publish an app | The [draft VM](../guest/publication.py) exports one saved tree. The [VM manager](../src/machines/publishing.rs) starts the release and [records its commit ID](../src/publications.rs). |
| Browse published apps | The [home page](../web/src/PublishedApps.svelte) requests `GET /api/published`. Each link opens `/auth/app/{id}` using the published app’s ID. Draft routes still require project ownership. |
| Send a chat message | The [host](../src/agent.rs) checkpoints the project VM and runs [Pi](../guest/pi.mjs) inside it. |
| Fork a project | The [VM worker](../src/vm/branches.rs) creates a new VM from a snapshot of the draft VM. The [host](../src/machines.rs) registers the new project under the same owner. |
| Undo an edit | The [host](../src/machines.rs) selects the previous code version. The [project helper](../guest/project.py) restores its tree as a new commit in the draft. |
| Connect a service | The [studio](../web/src/ConnectionsDialog.svelte) submits the key to the [host](../src/connections.rs). The [VM worker](../src/vm/secrets.rs) supplies the key to SmolVM’s host process and limits substitution to the selected hostname. |
| Check app services | The [Network dialog](../web/src/NetworkDialog.svelte) requests `GET /api/network` for the current owner. It shows service declarations and connection activity without reading payloads or waking sleeping VMs. |
| Check usage | The [usage dialog](../web/src/UsageDialog.svelte) requests `GET /api/usage`. The [host](../src/usage.rs) sums the current account’s recorded requests by project and time period. |

## Inspect a saved version

Open **History** beside a project in **My drafts** to inspect changes without starting the app. The [host](../src/http.rs) checks project access before looking up the version. The browser requests a version number, and Lumi resolves it to a commit ID in [SQLite](../src/history.rs).

| Request | How Lumi answers |
| --- | --- |
| `GET /api/projects/{id}/versions` | Return version numbers, timestamps, summaries and commit IDs from SQLite. The list needs no VM disk access. |
| `GET /api/projects/{id}/versions/{number}` | Compare the selected Git tree with the previous saved version. Compare version 1 with an empty tree. Return the changed paths and diff. |
| `GET /api/preview/{id}/{path}` | For a static preview, read the requested file from the current accepted commit. Lumi serves its bundled UI libraries separately. |

The [repository reader](../src/repository.rs) chooses how to fetch objects based on VM state. With a running VM, it sends object IDs to [`git cat-file --batch`](../src/repository/batch.rs) in the guest. For a stopped or suspended VM, it opens [`overlay.raw` read-only](../src/repository/offline.rs) and reads loose or packed Git objects from the ext4 image. The guest’s `/workspace/.git/objects` lives under `/upper/opt/debian/workspace/.git/objects` in that image.

Both paths use the same [tree traversal and diff code](../src/repository/objects.rs). History identifies binary changes and executable bit changes. It skips line comparisons above 2&nbsp;MiB or 100,000 lines combined. It marks a diff as truncated if rendering takes longer than two seconds or the output exceeds 4&nbsp;MiB. The list of changed paths stays available.

Lumi can run four Git reads at once. Each read accepts individual objects up to 32&nbsp;MiB and can traverse up to 100,000 tree entries. The offline reader can load up to 192&nbsp;MiB of Git packs and indexes per request. A request that exceeds a read limit fails without changing the repository. The version list still works because it only needs SQLite.

The VM’s lifecycle lock keeps a wake-up from changing the disk during a read. The reader holds the lock until the work finishes, even if the caller closes the dialog. If Lumi can’t confirm that the disk is idle, it returns an error. You can retry when the VM finishes changing state.

## Trace a published release

The [publication helper](../guest/publication.py) starts with the saved draft tree. When the app declares [artifacts](apps.md#publish-a-compiled-app), the [collector](../guest/artifacts.py) creates a temporary Git index in the draft VM. It reads source objects from the draft repository and adds the selected outputs to the release. A build runs in a separate checkout of that same source. Without a build command, the collector reads the declared files from the draft workspace. Git tracks the files and their executable bits. The release commit message lists any empty folders to recreate.

The release commit has no parents, keeping earlier draft versions private. A Git bundle carries the commit through the worker pipes to the published VM. Neither VM writes a bundle file. The helper pins the commit under `refs/lumi/releases/` on the published disk before starting the app.

After startup, the [host](../src/machines/publishing.rs) records the draft version and the separate release commit ID in SQLite. On restart, the published VM checks out that commit from its own repository. If installation or the database write fails, Lumi tries to reopen the last accepted release. A [rollback](README.md#roll-back-a-published-app) selects a specific saved release from that repository and leaves `/data` in place.

### Track a deployment

The owner can inspect [deployment history](README.md#check-a-deployment) independently of release history. The [host](../src/deployments.rs) records each attempt and its stages in SQLite. A failed attempt or a test can have a full timeline without creating a release.

| Owner request under `/api/projects/{id}` | Result |
| --- | --- |
| `POST /deployments` | Send the current draft revision and the `release` tag from `GET /publication`. Use `{"revision":3,"release":"unpublished"}` when there is no active publication. A stale tag returns HTTP 409. To roll back an active publication, also set `rollbackId` to a previous release’s `id`. HTTP 202 returns `{"id":"…"}` when the attempt starts. |
| `GET /deployments` | List the latest 20 attempts, newest first, with stage metadata and no output. |
| `GET /deployments/{attempt}` | Poll the returned attempt ID for stage results, retained output and the published app’s availability. |
| `GET /releases` | List saved releases, including their release commit IDs. |

Only one attempt can run per draft. The existing `POST /publish` waits for the result. When polling an asynchronous deployment, check both `status` and `availability`. A failed update can leave the previous release running. After a host restart, a deployment interrupted during the switch can have `unknown` availability.

## Trace a connection between apps

The [network test](../web/tests/network.spec.ts) runs a Node.js meter and a Python monitor in two VMs with internet access off. The browser sends requests to the meter. Only the meter talks to the monitor. The monitor serves HTTP and WebSockets over TCP and accepts readings over UDP. Both listeners use port `9000`. The monitor’s browser page stays on `8080`.

[![The meter sends a reading through its local alias. Two Iroh endpoints on the host carry the datagram between the guest bridges.](assets/network.svg)](assets/network.svg)

The [fork test](../web/tests/network-peers.spec.ts) keeps two callers on the same UDP source port. The collector replies in reverse order, restarts and tries to send a late reply to the old address. The test then changes ownership in the disposable workspace and checks that a denied packet leaves the collector asleep.

To exercise the release executable, build both variants and run this case from the repository root. The debug binary prepares temporary projects with a local model fixture. The release binary reopens the same disks and handles both wake-ups.

```sh
make build release
(cd web && LUMI_KVM_TEST=1 LUMI_BIN=../target/release/lumi ./node_modules/.bin/playwright test --workers=1 tests/network.spec.ts -g 'release executable')
```

The [host](../src/network.rs) can close a sleeping VM’s Iroh socket and keep its key on disk. The first caller reopens the endpoint with the same identity. Concurrent callers and the waking VM share it. To measure the cost on an idle Linux host, run the following test. It reports resident memory, open file descriptors and CPU use for up to 100 endpoints and compares connection times with and without opening a new endpoint.

```sh
./scripts/cargo test --locked --bin lumi network::transport::tests::endpoint_costs -- --ignored --nocapture
```

### Resolve the service

The meter declares a UDP [import](apps.md#declare-services-in-lumijson) called `sensor`. Its `project` names the monitor’s draft. Its `service` names the monitor’s `readings` export. The two apps choose their own port numbers.

| Request | Where to look |
| --- | --- |
| Find services without starting the monitor | Pi calls [`discover_services`](#use-the-project-mcp-server). The [service directory](../src/services.rs) reads the owner’s other drafts and their saved exports. |
| Save an edit | The [project helper](../guest/project.py) reads the declarations from the Git version. The host validates them and records them with the accepted commit ID in [SQLite](../src/schema.sql). |
| Connect from a draft | [`Workspace::resolve_service`](../src/services.rs) checks the caller’s import, owner, environment and destination export together. An alias can only reach the declared protocol and port. |
| Connect from a publication | The `network_machines` view selects the destination’s active publication and its saved version. Editing the draft has no effect until publication. A missing publication fails the lookup. |

The [VM manager](../src/machines/traffic.rs) allows up to 48 seconds to establish the Iroh connection, wake the receiver and check the route again. If a save or publication changed the destination in the meantime, Lumi fails the request. The receiving bridge then waits up to 20 seconds for its local listener.

Each TCP connection or UDP conversation takes one of 64 slots on each VM and one of 512 on the host. When those slots fill up, new connections fail and UDP packets can be dropped.

### Follow the first UDP packet

1. The [guest bridge](../guest/network.py) gives `sensor.lumi` a guest loopback address in the meter’s hosts file. It binds UDP port `19000` on that address. Opening a UDP socket or resolving the name leaves the monitor asleep.
2. The meter sends `42W`. The bridge reports the alias and protocol on a [TCP connection opened by the host](../src/network/link.rs) through SmolVM’s port forward to guest port `40587`. Each side checks a greeting specific to the current boot. The host knows the caller from that attachment.
3. Once the host resolves the service, the two [Iroh endpoints](../src/network/transport.rs) authenticate each other over host loopback. The [VM manager](../src/machines.rs) checks whether the monitor may wake and coordinates concurrent callers. An explicit **Stop** prevents another app from starting the monitor.
4. The monitor’s bridge checks `/proc/net/udp` for the listener before forwarding the first packet. A successful UDP `connect` alone can’t establish that the process has bound the port. Checking the guest’s socket table avoids sending the application an extra packet.
5. The bridge uses a separate UDP socket for each caller’s conversation so replies return to the right socket. The host releases both VM leases after 15 seconds without application traffic. The normal idle timeout then governs suspension.

The two guest links carry each UDP payload with a two-byte, big-endian length. The Iroh endpoints send one QUIC datagram per packet when it fits. Larger packets travel whole on individual unidirectional QUIC streams. Both paths preserve the boundaries of empty and binary packets. A restarted host has no backlog to replay.

In the one-way test the monitor saves a marker and sends no reply. Check the VM state through `GET /api/network` **before** asking for the marker. The HTTP status request could itself wake the monitor and hide a lost UDP wake-up.

### Follow a TCP connection

The meter imports the monitor’s `status` service as `monitor.lumi:19000`. A local TCP handshake with the bridge can complete while the monitor is still starting. The destination bridge forwards traffic on the first connection to the listener that succeeds. The host uses one bidirectional QUIC stream for each TCP connection.

The upload test exercises two cases that HTTP alone could miss. The server sends `ready` before receiving any data. The client sends a file, closes its write side and keeps reading until the server returns a digest. An open connection prevents idle suspension of either VM.

To inspect the Rust types, run `./scripts/cargo doc --locked --no-deps --document-private-items --open` and follow `lumi::services` and `lumi::network`. The [bridge tests](../guest/test_network.py) exercise the guest sockets and name bindings.

## Trace a connection from outside Lumi

The [host forwarding test](../web/tests/ingress.spec.ts) publishes a service, restarts Lumi and connects an ordinary TCP client before visiting the app. It lets the VM suspend after two idle seconds, wakes it with a UDP packet, then repeats the cold start with two UDP clients. The test also checks a port conflict, a guest port change and unpublishing. Run it with `make test-vm` or select `tests/ingress.spec.ts` in Playwright with `LUMI_KVM_TEST=1`.

The second test has Pi request two ports during an edit. It checks that a separate operator can approve a port before publication, add another while the app runs and revoke one while the other still carries traffic.

The [host listener](../src/machines/ingress.rs) matches the operator’s project, service and protocol against the accepted publication. The listener survives idle suspension. A connection acquires the same VM lease as a private import. The [VM worker](../src/vm.rs) obtains a private endpoint from SmolVM’s ports control socket for each published boot. The [network link](../src/network/link.rs) asks the guest bridge to confirm the service is listening. It then passes the client address to the [SmolVM gateway](networking-options.md#integration-in-lumi). The gateway sends traffic through virtio-net. Neither a proxy header nor an Iroh identity is required on the client.

By default the tests use host loopback. To test the gateway, set `LUMI_TEST_INGRESS_IP` to a non-loopback IPv4 address assigned to the host on an isolated test network. The fixture opens unauthenticated echo services there. The tests compare the guest’s TCP and UDP peer addresses with the client sockets, including after suspension.

[UDP forwarding](../src/machines/ingress/udp.rs) keeps one reply path per listener and client address, including the source port. During a wake it holds at most 32 datagrams per sender and 4 MiB per publication. After 15 seconds without traffic in either direction, the host closes the path and releases the lease. Replacing the publication cancels the old paths and discards queued packets.

## Trace a chat message

Lumi embeds the Pi coding agent in the VM’s Node.js environment. Each project has a persistent Pi session in `~/.lumi-agent/session.jsonl` inside its VM. The Node.js process runs only while Pi works on a request.

The [host](../src/agent.rs) takes an exclusive edit lock for the project and captures a [checkpoint](hosting.md#memory-and-disk-use). Pi edits the files the server uses, so the server can restart during the edit.

1. The [VM worker](../src/vm.rs) starts the [Agent Client Protocol (ACP) bridge](../guest/agent.mjs) without administrator privileges. The host sends `session/new` for a new project or `session/load` to resume a saved conversation.
2. [Pi’s session manager](../guest/pi.mjs) selects the last entry that Lumi accepted. If no saved session exists, Lumi imports the visible chat. The bridge refreshes the [project brief](#use-the-project-mcp-server), tracked filenames, recent commits, and activity.
3. Pi uses its OpenAI Responses provider through the [host gateway](../src/gateway.rs). The host supplies the key, model, and reasoning level and sets `store: false`. The [stream decoder](../src/gateway/decoder.rs) assembles events across network reads. The [session update handler](../src/agent/updates.rs) translates Pi’s notifications into activity in the studio.
4. Pi runs its own file, search, and shell tools. Lumi adds the [Playwright browser tool](../guest/browser.cjs), `discover_services` to find your other drafts’ services, and `request_connection` to send a name and hostname to the studio so you can [review access](apps.md#connect-an-app-to-a-service).
5. As Pi changes files, the bridge tells the studio to refresh the preview. When Pi finishes, the [project helper](../guest/project.py) commits changes and keeps them reachable under `refs/lumi/commits/`. It returns the starting and ending commit IDs, preview readiness, a summary and any warning.
6. The host saves the Pi session position, chat, activity and accepted commit ID in [one SQLite transaction](../src/history.rs). A changed commit creates a version even when the first edit adds only a binary file. A chat without an edit leaves the version unchanged. The host acknowledges the save and closes the bridge. The app server runs independently of the bridge.

If the app fails to start after an edit, Lumi saves the code and shows a warning. The next request can repair that version. If the chat request itself fails before the host saves it, the bridge restores the previous source. The next request resumes at the last saved position in Pi’s session.

On the next boot, [`Pool::prepare_worktree`](../src/machines.rs) asks the guest to check the working tree against the commit ID in SQLite. Before the first saved version it uses `refs/lumi/baseline`. The guest keeps interrupted changes under `refs/lumi/recovery/` and returns to the accepted commit, even if the host’s acknowledgement never arrived. Opening a draft leaves its revision and version history unchanged.

If the saved commit is missing, Lumi stops the operation. Preserve the VM disk and [recover the workspace](hosting.md#recover-a-workspace) from a matching backup. SQLite holds the commit IDs. Git holds the files.

The gateway records usage separately from the chat transaction. It creates a row when OpenAI starts a response stream and fills in token counts when it receives them. Canceling a turn or restoring a code version leaves those records intact.

### Use the project MCP server

Lumi’s [Model Context Protocol (MCP) server](../src/mcp.rs) binds each session to one draft. Pi uses the same tools through its private channel to the host.

| Tool | Result |
| --- | --- |
| `project_context` | The selected draft’s title, brief, starter and revision |
| `list_deployments` | Pass `{}` to list recent attempts for this draft, including tests. |
| `get_deployment` | Pass an `id` from the list to inspect stages, timings, exit codes and recovery. Neither deployment tool returns captured output. |
| `discover_services` | The project ID, title, service name, protocol and port of each export in the same owner’s other drafts. A declaration can exist even when the app is asleep or stopped. |
| `request_port` | Requests a port under the [host’s port policy](hosting.md#automatically-accept-new-requests) for an export of a signed-in owner’s project. Returns the existing decision on retry. |
| `list_port_requests` | This project’s requests, decisions, assigned addresses and whether each export matches the draft and publication. |

During an edit, Pi can also call `test_deployment({})` on the [current working files](apps.md#test-a-deployment-before-publishing). Only Pi’s private channel supports that tool. A standalone MCP client can inspect deployment metadata.

For example, call `request_port` with these arguments.

```json
{"service":"mqtt","protocol":"tcp","port":1883,"reason":"Let the workshop sensors publish readings."}
```

A local MCP client must request an export already saved in `lumi.json`. Pi can request a port while writing that file. The tool returns `staged` until [the host saves the turn](../src/history.rs). Only requests that match the accepted service name, protocol and guest port reach the host’s review queue. Losing the edit also discards the request.

In [auto accept mode](../src/machines/ingress/policy.rs), the host handles Pi’s requests at the end of the turn. It checks for new requests from standalone clients on startup and during maintenance. The `automatic` field on each request shows `queued`, `accepted` or `blocked`. A blocked request remains pending for manual review. A manual decision clears that field.

Both paths use the [same socket checks and publication lock](../src/machines/ingress/review.rs). MCP cannot approve a request, pick a host address or change the session’s project. An approved address can still be closed. Check **Network** for the current listener state.

To connect a local client, follow these steps.

1. In local mode, run `curl http://127.0.0.1:7842/api/projects` and copy the project’s `id`. With sign-in enabled, open `/api/projects` in your signed-in browser instead.
2. Configure your client to run `./lumi mcp --project project_id` over standard input and output. Replace `project_id` with the value you copied.
3. Use the same working directory and data directory as the running service. If you set `--data-dir` on the service, pass it to the client command too.
