# Run Lumi on Linux

The `lumi` executable includes the studio, database engine, and tools for each project’s virtual machine (VM). [Start Lumi](../README.md#start-lumi) as a regular user on x86-64 Linux with Kernel-based Virtual Machine (KVM) support.

By default the studio listens on the Linux machine’s loopback address. To give people a link they can open on their own devices, [set up HTTPS](#share-lumi-over-https). In a local workspace without sign-in, anyone who can reach Lumi can open every project, use saved connections, and run chat with the server’s OpenAI key. [Require sign-in](#require-sign-in-with-openid-connect) to keep each person’s drafts, connections, and usage private and let them [publish apps](../README.md#publish-an-app) for the workspace.

If you already run a build with the message bus, keep its executable and data directory together. This build needs a [fresh workspace](development.md#run-a-development-workspace).

## Give Lumi an OpenAI key

Chat needs an OpenAI key. Existing apps can run without one. The host keeps the key outside the project VM. If an app needs its own API key, use [Connections](apps.md#connect-an-app-to-a-service).

Pi sends conversation context, the project brief, filenames, and recent activity to OpenAI through Lumi. Tool results can include source code, command output, and screenshots. Keep secrets out of chat and anything the agent might read or capture.

Use the Linux account that runs Lumi to create a private key file.

```sh
mkdir -p "$HOME/.config/lumi"
touch "$HOME/.config/lumi/openai-key"
chmod 600 "$HOME/.config/lumi/openai-key"
```

Open `~/.config/lumi/openai-key` in a text editor and save the key on one line. Refresh Lumi and select your name or **Local workspace**. A model name beside **Coding agent** means Lumi found a key and can access KVM. Your first chat request checks whether OpenAI accepts the key.

Lumi checks `OPENAI_API_KEY` first. Even an empty value prevents Lumi from reading a file. If you leave the variable unset, Lumi reads `LUMI_OPENAI_KEY_FILE` or uses `~/.config/lumi/openai-key` by default.

## Run with KVM access

Run `./lumi doctor` under the same Linux account you use for Lumi. If you see `KVM accessible`, [start Lumi](../README.md#start-lumi) in the terminal. If `/dev/kvm` is missing, enable KVM on the host before running apps.

If you see `/dev/kvm unavailable to this user`, run Lumi as a temporary systemd service with the `kvm` group. Stop any previous copy of Lumi first.

Run this command from the folder containing `lumi`. The service reads the key from your home directory and opens `.lumi` in the current folder.

```sh
sudo systemd-run --unit=lumi-local --collect --service-type=exec \
  --working-directory="$PWD" --uid="$(id -un)" --gid="$(id -gn)" \
  --property=SupplementaryGroups=kvm --property=UMask=0077 \
  --setenv=HOME="$HOME" --property=KillMode=mixed \
  --property=TimeoutStopSec=180 \
  "$PWD/lumi" serve --data-dir "$PWD/.lumi"
```

On the same machine, enter `http://127.0.0.1:7842` in your browser’s address bar. The service ends at reboot.

| Task | Command |
| --- | --- |
| Check the service | `systemctl status lumi-local` |
| Read the log | `journalctl -u lumi-local` |
| Stop Lumi | `sudo systemctl stop lumi-local` |

## Require sign-in with OpenID Connect

Lumi uses OpenID Connect (OIDC) discovery. Release builds require an HTTPS issuer. The authorization and token endpoints must use the same scheme, hostname, and port as the issuer.

Choose who can access Lumi in your identity provider’s settings. Everyone you admit can use the server’s OpenAI key for chat, publish their own apps, and open all published apps.

Use a separate data folder when switching from a shared local workspace to private projects. Local drafts stay in the original folder. Once a workspace contains private projects, Lumi requires OIDC to open it. Keep the issuer URL and each user’s subject identifier (`sub`) stable. Lumi uses both to identify project owners.

### Register Lumi with your provider

1. Register Lumi as a confidential client. Enable the authorization code flow with PKCE (S256) and allow the `openid`, `profile`, and `email` scopes. Include profile claims in the ID token.
2. Register the exact callback address `http://127.0.0.1:7842/auth/callback` with strict matching. If you use `localhost` instead, change the hostname in both the callback and `LUMI_PUBLIC_URL`.
3. Save the client secret alone in `~/.config/lumi/oidc-secret` under the Linux account that runs Lumi. Set the file permissions with `chmod 600 ~/.config/lumi/oidc-secret`. Keep this file separate from the OpenAI key.

### Start Lumi with sign-in enabled

Stop any copy of Lumi using the same port. Set all four variables in the shell that starts Lumi. Replace the issuer and client ID with your provider’s values. Copy the issuer URL exactly, including any trailing slash.

```sh
export LUMI_OIDC_ISSUER=https://id.example.com/
export LUMI_OIDC_CLIENT_ID=lumi
export LUMI_OIDC_CLIENT_SECRET_FILE="$HOME/.config/lumi/oidc-secret"
export LUMI_PUBLIC_URL=http://127.0.0.1:7842
./lumi serve --data-dir "$PWD/.lumi-private"
```

If you need [KVM access through systemd](#run-with-kvm-access), export the four variables above and skip the `./lumi serve` line. Start the temporary service with those settings.

```sh
sudo systemd-run --unit=lumi-local --collect --service-type=exec \
  --working-directory="$PWD" --uid="$(id -un)" --gid="$(id -gn)" \
  --property=SupplementaryGroups=kvm --property=UMask=0077 \
  --setenv=HOME="$HOME" --property=KillMode=mixed \
  --property=TimeoutStopSec=180 \
  --setenv=LUMI_OIDC_ISSUER="$LUMI_OIDC_ISSUER" \
  --setenv=LUMI_OIDC_CLIENT_ID="$LUMI_OIDC_CLIENT_ID" \
  --setenv=LUMI_OIDC_CLIENT_SECRET_FILE="$LUMI_OIDC_CLIENT_SECRET_FILE" \
  --setenv=LUMI_PUBLIC_URL="$LUMI_PUBLIC_URL" \
  "$PWD/lumi" serve --data-dir "$PWD/.lumi-private"
```

### Check sign-in and sign-out

Open `LUMI_PUBLIC_URL` and select **Sign in**. After your provider sends you back to Lumi, select your name on the home page to verify the account. Apps can [use the same identity](apps.md#use-the-signed-in-persons-name).

Select **Sign out** to end your session in Lumi and its apps. On a shared computer, sign out of your identity provider separately. Lumi keeps sessions in memory for up to 12 hours. Restarting Lumi ends all Lumi sessions.

## Share Lumi over HTTPS

Give the studio one hostname and each app its own origin. In this example people open `https://studio.example.org`. When they publish an app, Lumi assigns it a stable address under `*.apps.example.org` and serves the draft on a different hostname.

1. Point both DNS names at your reverse proxy and issue a certificate covering the studio and the app wildcard. Choose a domain where other services don't share sensitive [parent-domain cookies](https://developer.mozilla.org/en-US/docs/Web/HTTP/Guides/Cookies) with apps. If your users run untrusted code, use a separate registrable domain for apps and test embedded previews with your browsers' cookie settings.
2. [Register an OIDC client](#register-lumi-with-your-provider) with the exact callback `https://studio.example.org/auth/callback`. Set the issuer, client ID and secret file described above. Check the provider's access policy. Everyone admitted can spend from the server’s OpenAI key.
3. Forward HTTPS on port 443 to the same private HTTP listener for both names. Preserve the original `Host`, replace client-supplied forwarding headers and set `X-Forwarded-Proto` to `https`. Allow WebSocket upgrades, stream responses without buffering, and allow time for a cold boot. Omit query strings from access logs. Login codes and single-use tickets travel there.
4. Restrict the backend port to your proxy. Configure the IP address Lumi actually sees as the TCP peer. For a proxy on the same machine you can keep the listener and trusted peer on `127.0.0.1`.

```sh
export LUMI_BIND=192.0.2.10:7842
export LUMI_PUBLIC_URL=https://studio.example.org
export LUMI_APP_DOMAIN=apps.example.org
export LUMI_TRUSTED_PROXIES=192.0.2.20
./lumi serve --data-dir "$HOME/.lumi-hosted"
```

Replace the example addresses with your own. `LUMI_BIND` includes the port, so omit `--port`. Separate multiple trusted addresses or narrow CIDR ranges with commas. Hosted mode requires the full VM build and all three OIDC settings. If those are incomplete Lumi refuses to start.

Open a draft, save a record in the preview, and open it in a new tab. Publish it, then open a link to a specific page in a second browser profile. Sign-in should return you to that page. Someone else's account can open the publication and cannot see your draft. If you get a 403 before sign-in, check the proxy peer, external scheme and Host header first.

Keep a copy of your previous binary, workspace and settings before upgrading. If routing fails, close the proxy route and restore the last working settings. For an incompatible workspace, [restore a matching backup](#recover-a-workspace) in its own directory.

## Open a local workspace over SSH

Forward the studio port from the Linux machine to your laptop. The studio, app previews, published apps, and WebSockets all use that connection. Each app keeps its own hostname under `.localhost`.

In VS Code with Remote SSH, forward port `7842` in **Ports** and open the local address it shows. You can also run this command on your laptop. Replace `user@server` with your SSH destination.

```sh
ssh -N -L 127.0.0.1:7842:127.0.0.1:7842 user@server
```

Keep the connection open and visit `http://127.0.0.1:7842`. With sign-in enabled, the local port and hostname in your browser must match `LUMI_PUBLIC_URL`. If VS Code chooses another local port, change it to the registered port.

In this configuration published links start with the loopback studio address. Each person using a different computer needs their own connection to that server. If the link starts with `http://127.0.0.1:7842`, forward that port before opening it.

If an old preview bookmark refuses to connect, reopen the project in Lumi and select **Open app in new tab**.

App records in the VM are available through either address. Browser storage belongs to one browser profile, hostname, and port. To access browser-only data from an older release, use the original bookmark in the same browser. If connecting over SSH, also forward the port shown in that bookmark to the same local port.

## Configure the workspace

Set these variables in the environment that starts Lumi. Restart Lumi after changing them.

| Variable | Default | Effect |
| --- | --- | --- |
| `LUMI_DATA_DIR` | `.lumi` in the working directory | Sets the workspace location. The `--data-dir` flag takes precedence. |
| `LUMI_AGENT_PRIVILEGES` | `standard` | Set to `extended` to [let Pi install Debian packages](#let-pi-install-debian-packages) in drafts with network access. |
| `LUMI_NETWORK_OPERATORS` | Unset | Comma-separated Lumi user IDs allowed to [review port requests](#review-requests-in-network) across the host. |
| `LUMI_FORWARDS_FILE` | Unset | Reads [TCP and UDP port mappings](#forward-a-published-service) from a host JSON file at startup. |
| `LUMI_MAX_RUNNING_MACHINES` | Unset | Sets a positive limit on [simultaneous VMs](#manage-vm-capacity). |
| `LUMI_ADMINS` | Unset | Comma-separated Lumi user IDs allowed to use [Operations](#open-operations). |
| `LUMI_LOG_READERS` | Unset | Comma-separated administrators who may also read private guest and deployment output. |
| `LUMI_ALERT_CPU`, `LUMI_ALERT_MEMORY`, `LUMI_ALERT_DISK` | `90` each | Host alert thresholds in whole percentages from 1 to 100. |
| `LUMI_ADMIN_BIND` | Unset | Enables a [private monitoring listener](#monitor-the-host) on a specific IP and port. |
| `LUMI_METRICS_TOKEN_FILE` | Unset | Path to the bearer token required when monitoring is enabled. |
| `LUMI_IDLE_SECONDS` | `900` | Sets the idle timeout in seconds. Use `0` to disable automatic suspension. |
| `LUMI_OPENAI_MODEL` | `gpt-6.3-astra` | Selects the chat model. |
| `LUMI_REASONING_EFFORT` | `medium` | Sets the reasoning level. Choose a value the model supports. |
| `LUMI_OPENAI_RATES` | Built-in rates for `gpt-6.3-astra` | Sets [prices for cost estimates](#how-lumi-estimates-costs) by model. |
| `LUMI_LOG_FORMAT` | `text` | Choose `json` for one structured event per line on standard error. |
| `RUST_LOG` | `lumi=info` | Set `lumi=debug` to include fast app reads, status checks and static assets. |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | Unset | Set a collector's full HTTP endpoint to [export traces](#export-traces). |

### Let Pi install Debian packages

By default, Pi can install tools in its home directory and add project dependencies with npm or pip. To let Pi install compilers and native libraries from Debian as well, set `LUMI_AGENT_PRIVILEGES=extended` in the server environment and restart Lumi. This applies to everyone who can edit a draft on this host. Lumi refuses to start with any value other than `standard` or `extended`.

Only enable this for people you trust to choose system packages. During a chat, Pi can request up to 16 exact package names at a time. Lumi runs a fixed installer as root inside that draft VM. It uses the image’s signed Debian repositories and can run package setup scripts as root. Pi cannot supply a repository, URL, shell command or installer option. Pi’s shell, app servers, jobs and project setup commands still run as a regular user. The installer requires **Network access** and follows the VM’s existing network rules.

Returning to `standard` and restarting Lumi stops future installs. Installed packages stay on the draft disk across restarts, code restores and forks. Even an interrupted edit or failed install can leave changes behind. For troubleshooting, ask Pi to check `/var/log/lumi-packages.log` in the draft. Published apps have a separate VM and [need their own runtime dependencies](apps.md#keep-dependencies-across-edits).

### Keep one app running or change its network access

Select the status beside the project name to open **App server**. Each time you publish, Lumi applies the draft’s current network setting to the published app. The first publication sleeps on the workspace idle timer, even if the draft stays awake.

For the published copy, open **My drafts → Services → Published app**. Turn on **Keep running when idle** to start it immediately and whenever Lumi starts. This reserves one VM slot. Updates preserve the setting. Turning it off allows idle sleep again and keeps current connections open. Unpublishing clears the setting and closes access. You can do both here without starting the draft.

Use the same dialog to [diagnose and retry a failed job](apps.md#restart-a-background-job). The web server can still work while a broker or worker is down.

| Setting | When to use it |
| --- | --- |
| **Keep running when idle** | Turn it on for scheduled work. Lumi starts the project when the service starts and skips [automatic suspension](README.md#how-long-the-app-keeps-running). |
| **Network access** | Leave it on to let the VM contact public services. Lumi enables it by default and blocks private network addresses. Turning it off also disables [connections](apps.md#connect-an-app-to-a-service). Save your work before changing it because the VM restarts. |

[Private services between Lumi apps](networking.md) work with **Network access** off. Lumi carries TCP and UDP traffic between the VMs on this host. Only the same owner’s other drafts can use a draft service. The same rule applies separately to published apps. Without sign-in, all drafts share one owner.

Select **Suspend** to free memory while letting another app wake the draft. Select **Stop** to prevent those wake-ups. Opening the draft yourself can start it again. [Check Network](#check-a-connection) if a service stays asleep or times out. There’s no need to expose extra host ports or change your DNS settings.

If the app server exits during a request, the browser may show a 502 error. The next visit prompts Lumi to check the server and reopen it if needed. Lumi never automatically repeats the failed request. If you were saving a record, check whether the change went through before you submit it again.

## Check a connection

Select **Network** on the home page and expand an app. The view updates every five seconds while visible. Choose **Refresh** to check sooner.

| What you see | What to check |
| --- | --- |
| **Offers** | Services this app makes available. Check that the service process is listening on the listed port inside its VM. |
| **Uses** | Services this app calls. Confirm the project, name and protocol. If you see **Not published**, publish the app that provides the service. |
| **Forwarded ports** | Host addresses that accept connections directly. A draft shows which ports will open when you publish it. |
| **Traffic** | Current incoming TCP connections and UDP conversations. A short request can finish between refreshes. When a request wakes the VM, Lumi shows how long the last wake-up took. |
| **Dropped packets** | UDP packets dropped by the current guest bridge or the host forwarding queue. The guest count resets when the bridge stops. The host count resets when Lumi restarts. Zero doesn’t guarantee that the receiver processed every packet. |

When the app runs but the service fails, ask Lumi to check the command that starts the service and inspect `/data/lumi-server.log` in the receiving VM. If the service works in a draft but fails after publication, check the [published dependencies](apps.md#keep-dependencies-across-edits) and the service versions on both sides.

## Forward a published service

To let a device or proxy wake an app, map a host address to one of its [named exports](apps.md#declare-services-in-lumijson). With no mappings, all exports stay private to Lumi. The operator chooses the addresses. The app chooses which services it offers and which ports they use inside the VM.

For LAN or VPN clients, bind the service to `0.0.0.0` inside the VM. Choose the specific host address when approving the port. Anyone who can reach that address and port can wake the VM. The service sees the [client IP and source port](networking.md#forwarded-host-ports) that reached Lumi. Configure access rules and encryption in the service.

### Review requests in Network

1. Sign in to Lumi. On the home page, select your name and expand **Lumi user ID**. Copy the entire ID starting with `oidc-`.
2. Set `LUMI_NETWORK_OPERATORS` in the environment that starts Lumi and restart the service. For the systemd command above, add `--setenv=LUMI_NETWORK_OPERATORS=oidc-…` before the executable, replacing the example with your ID. Use commas for multiple operators. By default nobody can approve requests.
3. Ask Lumi to connect an external device to the app. For example, “I want my keyboard to send UDP packets to the synth on port 9000. Request a port for it.” When the edit is saved, select **View in Network** in chat. Owners see their own requests. Operators can review requests from every project under **Network → Port requests**.
4. Check the service, reason, project and owner. Select **Review port**. The default address, `127.0.0.1`, accepts clients on the host only. For a keyboard on your network, enter the host’s LAN address. Choose an available host port and select **Approve**. Give the device the address and port shown in **Network**.
5. Publish the app. If the published version already offers this service, approval opens the port immediately. **Listening** means Lumi has opened the host socket. The VM can still be asleep.

**Deny** declines a pending request. **Revoke** closes the approved listener and its connections immediately. Other ports stay open. Repeating the request leaves the decision in place. An operator can review it again.

Approval covers one project, service name, protocol and guest port. Changing any of them requires a separate approval. Unpublishing or publishing a version without that exact export closes the listener. Publishing a matching version opens it again unless you revoked approval.

If you move the studio or monitoring listener to a TCP port that an operator already approved, Lumi starts with that forwarding rule **Blocked**. In **Network**, revoke the approval and choose another host port. A UDP service can still use the same port number.

### Automatically accept new requests

Lumi starts in **Manual review** mode. To let all signed-in app authors request ports without waiting for individual approvals, sign in as a [network operator](#review-requests-in-network). Open **Network → Port policy**, choose **Auto accept**, enter a host IPv4 address and select **Save policy**.

For example, if you choose `192.168.1.20` and the agent requests TCP port `1883`, Lumi assigns `192.168.1.20:1883`. The host must have that IP address. The default `127.0.0.1` limits access to the host itself. Anyone who can reach the selected address and port can contact the published service without signing in to Lumi.

- Each new request uses the same port number as the guest service. TCP and UDP can share a number. If an app, a forwarding rule or another process already uses that socket, the request stays pending for an operator to review. Freeing the port later does not automatically approve the request.
- Only a matching published app can receive traffic. Lumi checks availability before approval and binds the listener on publication. If the app already publishes this service, the port opens as soon as Lumi accepts the request.
- The policy survives restarts. Changing the IP address or switching back to **Manual review** affects future requests. Existing approvals keep their addresses. Use **Revoke** to close those ports. Pending requests from before the change still need an operator.

### Configure a forwarding file

You can also configure host ports in a file. Use a distinct host address, protocol and port combination for every mapping, including those approved in Network. Lumi rejects duplicate bindings at startup.

1. Ask Lumi to run the service in the app and declare an export. For the [weather station example](apps.md#declare-services-in-lumijson), the exports are `temperature` and `reading`.
2. Open **Network** and expand the station under **Drafts**. Copy its **App ID**. This is the project ID. The published VM has a different ID.
3. On the Linux host, save the following array as `~/.config/lumi/forwards.json`. Replace both placeholders with that project ID.

```json
[
  {
    "project": "<station-project-id>",
    "service": "temperature",
    "protocol": "tcp",
    "listen": "127.42.0.2:19000"
  },
  {
    "project": "<station-project-id>",
    "service": "reading",
    "protocol": "udp",
    "listen": "127.42.0.2:19000"
  }
]
```

4. Run `export LUMI_FORWARDS_FILE="$HOME/.config/lumi/forwards.json"` in the environment that starts Lumi and restart it. For the systemd command above, add `--setenv=LUMI_FORWARDS_FILE="$HOME/.config/lumi/forwards.json"` before the executable.
5. Publish the station. Check **Network → Published apps → Forwarded ports**. On the host, run `curl http://127.42.0.2:19000/temperature`. To test UDP, use the [Python client](apps.md#read-the-temperature-over-udp) with `("127.42.0.2", 19000)` as the destination.

The example listens on host loopback. A local proxy can use that address. For two databases that both need TCP port `5432`, try `127.42.0.2:5432` and `127.42.0.3:5432`, or use two different ports on one IP. To accept traffic directly from devices, choose a specific IPv4 address assigned to the host on your LAN or VPN. Lumi leaves firewall rules, network routes and DNS to you. Use ports from 1024 through 65535. Each address, port and protocol combination must be unique.

Lumi reads the file at startup and restores matching active publications without starting their VMs. Restart after editing the file. A draft or fork never inherits a listener. For file mappings, publishing a new version moves traffic to the current guest port if the name and protocol still match. Removing the export, changing its protocol or unpublishing closes the port and its connections.

If a host port is busy during an update, the current release stays available. If a port is busy at startup, Lumi leaves that app’s forwards closed and reports the problem under **Network**. Free the port and republish the app or restart Lumi.

## How Lumi estimates costs

Open **Usage** on the home page or select the chart icon in chat. The report shows model requests, token counts, and estimated costs by project. **This month** starts on the first day of the month at midnight UTC. **All time** includes previous months in this workspace. Other services that use the same OpenAI key have separate usage.

Lumi uses the token counts OpenAI returns for each request. It includes cached reads and writes in the input total and reasoning tokens in the output total. If a stream ends before OpenAI reports usage, Lumi flags the missing counts. If some requests lack prices or counts, the partial estimate covers only the requests Lumi can price.

The built-in rates follow [OpenAI’s standard GPT-6.3 Astra pricing](https://developers.openai.com/api/docs/models/gpt-6.3-astra) and [cache write pricing](https://developers.openai.com/api/docs/guides/prompt-caching). Lumi records each estimate when the request runs, so rate changes affect future requests only. Check OpenAI for the actual bill and remaining credit. Lumi doesn’t set spending limits.

To override rates, set `LUMI_OPENAI_RATES` to a JSON object keyed by model name. Prices use US dollars per million tokens. This example reproduces the built-in rates. The long-context rates apply to the whole request when input exceeds 272,000 tokens.

```sh
export LUMI_OPENAI_RATES='{
  "gpt-6.3-astra": {
    "input": 8, "cachedInput": 0.4, "output": 40,
    "longContext": {
      "above": 272000, "input": 16, "cachedInput": 0.8, "output": 60
    }
  }
}'
```

For a model with one price tier, omit `longContext`. Models without rates still show token counts when available.

## Manage VM capacity

Each VM has 2 vCPUs and 2 GiB of guest RAM. Leave room for the host, disk cache, and bursts of work such as installing packages or compressing checkpoints. Measure the busiest mix of apps you expect to run before raising the limit.

A draft and its published copy can both run. Forking needs a temporary second VM too. Opening another tab on the same machine shares its existing slot. Keep at least one slot free if you expect to fork a running draft.

Each always-on draft and active always-on publication keeps a slot across restarts, including a failed boot. Lumi refuses a limit smaller than their combined count. Leave room for the draft when publishing an update. At capacity you can stop a draft in **App server** or turn off **Keep running when idle** for a published app and let it sleep. Unpublishing stops the published copy and frees its slot.

At capacity, Lumi can suspend the least recently used idle VM early. The eligibility threshold is the idle timeout clamped to 2–60 seconds. Edits, active connections and always-on VMs prevent automatic suspension. Setting `LUMI_IDLE_SECONDS=0` also disables early suspension.

When all slots are busy, the browser gets HTTP 503 with `Retry-After`. Wait for an edit or connection to finish, or stop an unused machine in **App server**. A raw TCP client needs to reconnect. A UDP sender must tolerate lost packets.

## Open Operations

1. [Enable sign-in](#require-sign-in-with-openid-connect). Sign in, select your name and copy your full **Lumi user ID**.
2. Add your ID to `LUMI_ADMINS` in the environment that starts Lumi and restart the service. To also let an administrator read private output, add their ID to `LUMI_LOG_READERS`. Use commas between IDs.
3. Open **Operations** from your workspace. Administrators can see app names, owner IDs, machine and service information, and control running machines across the host. Review host port requests separately with [Network permissions](#review-requests-in-network).

The shared local account cannot open Operations. With no administrators configured, Lumi skips the collector. The [Prometheus listener](#monitor-the-host) works independently.

### Read the dashboard

**Overview** shows host CPU, memory and the filesystem containing the workspace. Host CPU reaches 100% when all logical cores are busy. For a VM, 100% means one host core. Host RAM for a VM measures its resident process memory, which includes overhead and shared pages. The **Inside the guest** reading shows what Linux inside the VM sees. Compare that with the assigned 2 vCPUs and 2 GiB of RAM.

**Host information** shows the Lumi version, Linux kernel, host uptime, KVM access, agent privileges, idle timeout and running limit. **Guest allocations** adds up assigned vCPUs and memory for all drafts and active publications, including machines that have never started. If the current running limit is lower, it shows what can run together under that limit. Temporary VMs can also use slots.

**Machines** lists drafts and published copies separately. Open a machine to see the largest guest processes by memory, services, connections, forwarded ports and the app’s deployments. A VM can be running with a failed web server or background job. **Services** shows the last supervisor report. Declared ports alone do not establish that a service is healthy.

**Wake history** groups successful starts and resumes by cause for the selected hour, day or 30 days. For example, a forwarded connection and an app visit count separately. The current run shows its own uptime. Average uptime uses only runs that began in the selected range and have a recorded end. A crash or dropped event can leave the duration unknown. Wake history starts when the host first collects these records.

Lumi samples the host every five seconds, checks responding guests roughly every 20 seconds and scans storage once a minute. Inspections skip busy machines and never start a VM, take a traffic lease or reset its idle timer. Guests can still serve traffic during inspection. Lumi discards late replies after a reboot. Missing readings appear as gaps. The workspace database keeps five-second samples for an hour, minute averages for a day and hourly averages for 30 days.

**Storage** counts allocated blocks for sparse disks, suspended state, checkpoints, runtime files and the database. Hard links count once. Guest logs are part of the guest disk. This is an estimate of files in the workspace. Other directories, filesystem metadata and shared extents can affect the host’s free space.

### Investigate and act

**Logs** searches recent lifecycle events, network and capacity errors, HTTP server failures, alerts, audited actions and deployment stages. Paste a trace ID from a failed request or filter by machine, owner, role, component, level and local time. Lumi shows up to 250 matches. The operations journal keeps up to 50,000 events for 30 days and can drop platform events during overload. Deployment stages follow the app’s own history retention. For detailed server traces, see [Find a failed request](#find-a-failed-request).

**Guest output** requests up to 8 KiB each from the running guest’s server and job log, build log and package installer log, where readable. **Private output** reads retained deployment diagnostics, which expire after seven days. Both actions require the two permissions above and record access in **Audit**. Treat the output as sensitive. Secret filtering is best effort. Lumi does not copy guest logs into the operations journal.

**Suspend**, **Restart** and **Stop** interrupt active connections. Suspend and stop turn off always-on mode. Traffic can wake a suspended machine. Stopping revokes automatic network wake until the app starts again. An edit in progress or a different boot prevents the action. In **Storage**, a configured [VM limit](#manage-vm-capacity) can be lowered temporarily using free slots, then raised back to the configured maximum. A host restart restores that maximum. Each change needs confirmation and a reason. Keep secrets out of the reason.

**Alerts** opens an incident after three consecutive readings at or above a threshold, at full capacity, or with a detected service, port or network failure. A web service or job failure must appear in three separate guest reports from the same boot. Refreshing the page does not advance this count. The journal records both opening and recovery. Open incidents survive a host restart. On supported browsers **Notify me in this tab** sends a browser notification for new incidents while Operations stays open. Use the monitoring listener for unattended monitoring.

## Monitor the host

Set `LUMI_ADMIN_BIND` to a private address such as `127.0.0.1:9091` and `LUMI_METRICS_TOKEN_FILE` to a private file containing one random token. Keep this listener off both public routes. Restrict it to your collector and operators, including from guest egress.

| Path | What it checks |
| --- | --- |
| `/healthz` | The HTTP runtime responds. |
| `/readyz` | Startup completed, KVM is accessible and the server is accepting work. A full pool can still serve running apps. |
| `/metrics` | Send the file contents as a bearer token. Prometheus can collect VM counts, wake latency, capacity refusals, HTTP activity, connections, UDP drops and disk usage. |

Scrapes don't start machines. Compare `lumi_machines_reserved` with `lumi_machine_limit` to see how many slots are occupied, including boots and temporary guests. A zero limit means unlimited. Watch `lumi_workspace_available_bytes` for disk pressure. Checkpoint reuse measures shared data, so adding reused bytes to new bytes overstates disk growth.

## Memory and disk use

Each running VM has two virtual processors and 2&nbsp;GiB of guest memory. Pi and the preview share one VM. Each [fork](README.md#what-a-fork-copies) and [published app](README.md#what-publishing-changes) runs in its own VM. Unpublishing stops the app and keeps its disk for later use.

In a local test before the switch to Pi, an idle task list used about 210&nbsp;MiB of host memory. Running the agent, compiling packages, or opening a browser can increase it.

An earlier test with two copies of a task list measured the following disk use. These figures predate Pi and exclude edit checkpoints.

| Project state | Approximate disk space per project |
| --- | ---: |
| First start | 22&nbsp;MiB |
| Sleeping, including the saved copy of memory | 575&nbsp;MiB |
| After resuming and stopping | 190&nbsp;MiB |

The first suspension created a shared archive of about 1&nbsp;GiB in that test. Allow separate space for the executable and shared tools. Upgrades can leave older copies of the tools on disk.

Before Pi works on each chat request, Lumi briefly pauses the VM to capture its memory and disk state. Creating a fork also takes a checkpoint of the original. Lumi keeps the five most recent checkpoints per project.

[SmolVM’s incremental storage](https://github.com/smol-machines/smolvm/blob/v1.46.5/docs/incremental-checkpoints.md) shares unchanged chunks through hard links under `machines/checkpoints/`. The draft VM keeps its Git repository on disk, so expiring a checkpoint leaves [History](README.md#review-a-saved-version) intact.

The first checkpoint can take longer as SmolVM compresses the initial copy. The live VM resumes while compression runs. VM disks grow as you add packages, databases, and uploads.

In a local release build, `lumi vm-smoke` captured six checkpoints of a test app after running Chromium. The first wrote 633&nbsp;MiB of new data. Each later capture wrote 145–181&nbsp;MiB. The VM paused for 91–241&nbsp;ms per capture, and each capture took 1.6–3.1 seconds overall. These measurements used temporary storage in memory. Your disk speed and the contents of the VM affect both times.

Run `du -sh .lumi` from the folder where you started Lumi to measure the default workspace. Use `du -sh .lumi/machines/checkpoints` to measure edit checkpoints.

If a VM stays awake after the idle timeout, check **Network** for open TCP connections. A database connection pool or a long-lived WebSocket can keep both VMs running. Ask Lumi to close unused connections. UDP conversations expire after 15 seconds without traffic.

## Back up and recover

**Back up the entire workspace and the matching executable.** Keep the host’s forwarding file with your service configuration and check its addresses before restoring on another machine. SQLite records which Git commit belongs to each version and release. The VM disks contain the Git repositories. A database backup alone can’t restore code, app records, or uploads. Browser storage stays in your browser profile.

Lumi encrypts [connection keys](apps.md#connect-an-app-to-a-service) in SQLite. Protect your backup because it also contains the file that decrypts them. Without the matching `connections.key`, Lumi can’t open saved connections. Keep `bus-keys/` with the database and VM disks. Each draft and published app needs its original private key to start. A replacement key would give it a different app ID and address.

| Workspace path | Contents |
| --- | --- |
| `lumi.sqlite3` and related files | Project ownership, usage, chat, briefs, version and release commit IDs, published links, encrypted connections, access grants, and service declarations for saved versions |
| `bus-keys/` | One private Iroh key per VM, named `<app-id>.key`. Only the Linux account running Lumi should have access. |
| `connections.key` | Encryption key for saved connections. Only the Linux account running Lumi should have access. |
| `machines/` | VM disks and checkpoints, including draft and published Git repositories, Pi sessions, packages, app databases, and uploads |
| `lifecycle/` | VM settings, including whether another app can wake the VM after a restart |
| `preview-port` (when present) | The port for older app bookmarks or the port Lumi chose for `--port 0` |

### Copy the workspace

Stop Lumi with `Ctrl+C` or stop its service. Wait for the process to exit so each VM can finish writing to disk. Do this before an upgrade too, since Lumi uses its own executable to launch VMs.

From the directory containing `lumi` and `.lumi`, run the commands below. If you use a different workspace, replace the source `.lumi` in the first `cp` command with that path.

```sh
backup=$(mktemp -d "$HOME/lumi-backup.XXXXXXXX") &&
  cp -a --sparse=always .lumi "$backup/.lumi" &&
  cp -p ./lumi "$backup/lumi" &&
  printf 'Backup saved in %s\n' "$backup"
```

Wait for `Backup saved in` and copy the folder it names to separate storage. Preserve permissions, hard links, and sparse files to keep disk usage down. Back up your OpenAI key, OIDC client secret, and service settings separately.

### Recover a workspace

Keep the current workspace intact until you’ve checked the backup. Restoring a workspace replaces every project with its state at backup time.

1. Stop Lumi and move the current workspace and executable aside.
2. Copy the backup’s `.lumi` folder and `lumi` executable to their original locations. Preserve permissions, hard links, and sparse files.
3. Start Lumi with the restored executable and the same data directory.
4. In **My drafts**, open **History** and select an earlier version. Check that Lumi can read its changes. Open the app and check a record you saved before the backup. Check **Published apps** separately because each published app has its own records.
5. Review **Connections**. The backup restores the keys and app access grants in effect when you made it. Replace any keys you rotated since then.
6. Open **Network** to check which services the restored versions offer and use. Try a read from each linked app. A backup contains the service settings. Apps must reconnect after a restart.

## Find a failed request

When a chat or app server action fails, select **Copy error ID** beside the message. Give the ID to whoever runs Lumi. They can find the request without needing your chat or a screenshot. In the browser’s Network panel, the same value appears in the response header `X-Trace-Id`.

If you used the systemd command above, replace `PASTE_ID_HERE` with that ID.

```sh
journalctl -u lumi-local --since today -o cat | grep -F 'PASTE_ID_HERE'
```

For a project action, a 409 response usually means a conflicting edit or an outdated revision. Reopen the project to get its current state. For a 503, check whether the VM or service is available. For a 500, look for **Project operation failed** under the same error ID.

Read the events in time order. A chat request can return HTTP 200 as soon as streaming starts. Look for **Agent turn finished** to see whether Lumi saved the change, stopped, timed out, or failed. The `stage` field narrows down a failure. Compare `duration_ms` on VM commands and model requests to see where the time went.

Lumi writes diagnostics to standard error. The host records route templates, project IDs, status codes, timings and token counts. It leaves out chat text, file contents, cookies, sign-in codes, request bodies and app URLs. The programs you run inside a VM write their own output to `/data/lumi-server.log`. Review that file for private information before sharing it.

## Export traces

Lumi generates trace IDs locally. To see the timing of each step in a trace viewer, send spans to an OpenTelemetry collector you control. For a collector on the same machine, set this variable before starting Lumi.

```sh
export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://127.0.0.1:4318/v1/traces
```

For systemd, pass the setting with `--setenv=OTEL_EXPORTER_OTLP_TRACES_ENDPOINT="$OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"` in the start command. Lumi sends OTLP over HTTP with protobuf and uses the service name `lumi`. If you already set `OTEL_EXPORTER_OTLP_ENDPOINT`, Lumi uses that base URL with `/v1/traces` appended unless the trace-specific setting overrides it. To turn off export, set `OTEL_TRACES_EXPORTER=none`.

Search the collector for the error ID. Open `agent.turn` to see the model requests for one chat message, or `vm.command` to see a project's boot, restore and shutdown operations. Apps that support distributed tracing can continue the trace from the `traceparent` header Lumi sends to their server.

## Fix startup problems

Start with the symptom you see in the workspace or the service log. Keep the VM disks intact while you investigate.

| Symptom | What to check |
| --- | --- |
| The home page shows **Create draft** | Select your name or **Local workspace**. Check the [key file](#give-lumi-an-openai-key) and [KVM access](#run-with-kvm-access). |
| Sign-in fails or expires | Check [the issuer, callback, and client settings](#require-sign-in-with-openid-connect). Start sign-in again in the same browser. |
| The browser shows `403 Forbidden` after you follow a link | Paste the workspace address into the address bar. Lumi blocks requests from other sites. |
| Projects disappear after a restart | Check the working directory, `LUMI_DATA_DIR`, and `--data-dir`. A different path can open an empty workspace. |
| History lists versions but can’t open one | Retry after any VM startup or shutdown finishes. If the disk or Git commit is missing, preserve the workspace and [recover a matching backup](#recover-a-workspace). A commit ID alone can’t recreate the files. |
| The saved app port is busy | Free the port in `preview-port` so older bookmarks keep working. |
| The VM fails to start | Check KVM permissions, free disk space, and the Lumi service log. |
| Startup reports an incompatible workspace format | Reopen the workspace with its matching executable. For a fresh workspace, choose a new directory with `--data-dir`. |
| A machine key is missing or mismatched | Restore the matching `bus-keys/` directory from the [workspace backup](#back-up-and-recover). Lumi checks that the public key matches the app ID. |
| One app can’t reach another | Check [**Network**](#check-a-connection). Confirm that both apps belong to the same owner and are both drafts or both published. Start a stopped receiver and check the service name and protocol. |
| The VM runs but the app won’t open | Open **App server** and select **Restart** or **Start**. Ask Lumi to inspect `/data/lumi-server.log` if the app still won’t open. |
