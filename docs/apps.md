# Store app data and run a server

Lumi’s built-in server can save records and files for a web page. Use it for apps like the [task list](#save-a-task-without-overwriting-another-tab). Run a [custom server](#run-a-custom-server) if you need your own routes, WebSockets, or connections to other services.

## Choose where to save files

Each project has a [Linux virtual machine (VM)](README.md#where-your-app-runs). Ask Lumi to keep the app’s code and data in separate directories.

| Directory | What to keep there | What happens when you restore a version |
| --- | --- | --- |
| `/workspace` | Source code, web assets, and `lumi.json` | Lumi restores the earlier code from Git. |
| `/data` | Records, databases, and uploads | The app keeps the current data. |

If you change a database schema, check that older code can still read the current records. Try the migration in a [fork](README.md#what-a-fork-copies) first. [Back up the workspace](hosting.md#back-up-and-recover) before changing the original.

## What can run in a VM

Pi can run shell commands, install packages, compile code and test your app. Pi and the app share the draft VM’s [2 virtual CPUs and 2 GiB of memory](hosting.md#memory-and-disk-use). Both run without administrator privileges in `/workspace`. The VM has no direct mount of your host’s project directory.

| Task | Tools in the VM |
| --- | --- |
| Search files and review changes | ripgrep and Git |
| Run code and install packages | Python with pip, Node.js with npm, and a C/C++ toolchain |
| Test the app in a browser | Playwright with Chromium |

### Can I use Rust?

Yes. Python is optional. A [custom server](#run-a-custom-server) must run as a regular user in the Linux VM and start listening on `0.0.0.0:8080` within about 20 seconds.

The [default VM image](../guest/Containerfile) leaves out Rust, Cargo, Go and Java. Pi can install tools in its home directory without administrator access. If your operator [allows Debian packages](hosting.md#let-pi-install-debian-packages), Pi can also install tools such as `rustc`, `cargo` or `golang-go` and native libraries such as `libsqlite3-dev` in the draft. Downloads require [Network access](hosting.md#keep-one-app-running-or-change-its-network-access), which allows public services and blocks private IP addresses.

Ask Pi to compile the server in the draft and [publish the executable](#publish-a-compiled-app). The published VM can start the server without Rust or Cargo installed. If the executable needs shared libraries, use ones available in the base VM or bundle them with the app.

### Can I run an MQTT broker?

Yes. Run the broker as a background job alongside the web server. Lumi doesn’t include a broker. This `lumi.json` example assumes your project supplies an executable called `mqtt-broker` configured to listen on TCP port `1883`.

```json
{
  "jobs": [
    {
      "name": "broker",
      "command": "./mqtt-broker",
      "restart": "always",
      "tcpExport": "mqtt"
    }
  ],
  "exports": {
    "mqtt": { "protocol": "tcp", "port": 1883 }
  }
}
```

The job starts the broker. The export lets [other Lumi apps](#connect-to-another-lumi-app) connect to it. To [connect physical sensors](#connect-a-device-outside-lumi), have the broker listen on `0.0.0.0:1883`, publish the app and arrange port forwarding. The broker must authenticate those clients.

Jobs pause while the VM sleeps. A [new connection can wake it](networking.md#wake-up-and-suspension). Each connected sensor keeps the VM awake and uses one of its [64 shared service connection slots](networking.md#capacity-and-failure-modes).

To start the broker whenever Lumi starts, open **My drafts → Services → Published app** and turn on **Keep running when idle**. Configure the draft separately in **App server**. Keep broker records in `/data`. Clients should reconnect after a restart or update.

### Restart a background job

Use a command string like `"python import.py"` for work that should run once each time the app server starts. Lumi records the exit and leaves it alone. A restart of the whole app runs that command again.

For a service that should keep running, use a named job as in the broker example. Choose a unique lowercase name up to 63 characters, using letters, digits and internal hyphens. Keep the command in the foreground. You can mix strings and named jobs in the same list, up to 128 jobs.

- With `"restart": "always"`, an unexpected exit, even a successful one, restarts just that job. Lumi waits 1, 2 and 4 seconds between attempts, then shows **Failed**. A minute of continuous success resets the retry count.
- Without `tcpExport`, **Running** means the process is alive. For a TCP service, set `tcpExport` to the name of an export. The job or one of its children must listen on that port within 20 seconds. Losing the listener for 5 seconds also triggers recovery.
- When publishing, all explicitly checked listeners have 20 seconds together to open. If one fails, Lumi rejects the update and tries to reopen the previous release. Check for data changes the failed update may already have made.

Under **My drafts → Services**, choose **Draft** or **Published app**. Check the web server and each job separately. Open **Recent activity** for timestamps and select **Retry** after a failure to start a fresh round of attempts. Checking status leaves sleeping apps asleep. Full command output stays in `/data/lumi-server.log` in the VM.

**Listening** in **Network** means the host port is open. **Listening** beside the job in **Services** means the process owns a listening socket in the VM. To check MQTT delivery, send a reading from a sensor and verify that a subscriber receives it.

## Connect to another Lumi app

Ask Lumi to [connect two apps](networking.md) with an ordinary HTTP client, a WebSocket, or a TCP or UDP socket. A background job can listen on a private port while the built-in server serves your page. Pi declares the services each app offers and uses in [`lumi.json`](#declare-services-in-lumijson). Lumi applies them when it saves the version.

Your drafts can use services offered by your other drafts. The same rule applies separately to your published apps. Tests in a draft or fork can change real records in another app if they call a service that accepts writes.

## Connect a device outside Lumi

Sign in and tell Lumi what needs to connect. For example, “Run an MQTT broker with password authentication and request TCP port 1883 for my sensors.” Lumi can set up the service and ask the server operator for a host port in the same edit. You can check the decision from **View in Network** in chat or **Network → Port requests** on the home page.

The [server operator](hosting.md#review-requests-in-network) can assign a host address and port or [automatically accept new requests](hosting.md#automatically-accept-new-requests). In auto accept mode, a busy port still needs manual review. Publish the app and wait for **Listening**. Configure the sensors with the address shown there, which can differ from the port inside the app. These clients skip Lumi sign-in. The broker must authenticate them.

If the device can reach Lumi but the app never responds, ask Pi to check that the service listens on `0.0.0.0` inside the VM. A service listening only on `127.0.0.1` can’t receive LAN traffic. The service can read the device’s IP and source port from its socket.

Other Lumi apps can use private imports without requesting a port. Opening an app in a browser also needs no port request.

## Connect an app to a service

Use **Connections** to give your draft and its coding agent access to a service. Both can make real requests with the key’s permissions, even during a test. Choose a read-only key if the app only needs to display information. [Published apps](README.md#what-publishing-changes) have no access to these connections.

1. Ask for the integration in chat. Select **Review connection** if Lumi requests access. You can also select the plug icon in chat and choose **Add connection**.
2. Check **Service host** against the provider’s documentation. Enter the exact API hostname, such as `api.github.com`. Leave out paths and port numbers.
3. Keep the suggested **Connection name** or choose a unique name like `GITHUB_TOKEN`. The agent uses this name in your app.
4. Paste the key alone in **API key or token**. Keep it out of chat, source files, and logs.
5. Select **Save and connect**. If you already saved the key, choose **Connect** beside the matching host instead. Wait for the app to reload, then ask Lumi to continue.

Save a connection from the home page if you want to choose apps later. In each project, open **Connections** to grant access or select **Disconnect**. Without [sign-in](hosting.md#require-sign-in-with-openid-connect), anyone with workspace access can use saved connections.

Save unfinished work before changing access because Lumi stops the affected VMs. On the home page, **Replace key** updates all connected apps. The next service request can wake a sleeping app with the new key. Apps you stopped with **Stop** stay stopped. **Delete** disconnects every app that uses the key. Revoke the key at the issuing service to stop its use elsewhere.

### Use a connection in a backend

Pi can see your connection names, hosts, and which connections this app can use. The backend receives a placeholder in the named environment variable. Send the placeholder in an HTTPS request header to the exact service host. [SmolVM substitutes the key](https://github.com/smol-machines/smolvm/blob/v1.46.5/docs/credential-substitution.md) as the request leaves the VM.

For example, a Python backend can check which GitHub account owns a token. This example uses a `GITHUB_TOKEN` connection to `api.github.com`. Keep this code on the server.

```python
import json
import os
from urllib.request import Request, urlopen

request = Request("https://api.github.com/user")
request.add_header("Authorization", "Bearer " + os.environ["GITHUB_TOKEN"])
with urlopen(request, timeout=10) as response:
    username = json.load(response)["login"]
```

### Check whether a service will work

Turn on [**Network access**](hosting.md#keep-one-app-running-or-change-its-network-access) to use a connection. Services available only at private IP addresses stay out of reach.

| Requirement | What to check |
| --- | --- |
| Protocol | Use HTTP/1.1 over HTTPS on port `443` with a publicly trusted certificate. SmolVM blocks WebSocket upgrades to connected hosts. |
| Authentication | Keep the placeholder intact in a request header. Lumi doesn’t replace it in URLs or request bodies. |
| Size | Request bodies can be up to 8&nbsp;MiB. Keys must fit in 8&nbsp;KiB after JSON escaping, with no spaces or line breaks. |
| Access | A project can use up to 100 connections. Only connect services you trust to handle the key. |

## Use the signed-in person’s name

When the host requires sign-in, Lumi handles sign-in before opening an app. You can ask the agent to “Show my name above my task list” without setting up a separate login. The owner can open the draft. Everyone who signs in to Lumi can open the published app.

With the built-in server, load `/lumi/runtime.js` and call `lumi.auth.me()`. For example, this page greets each visitor.

```html
<h1>My tasks</h1>
<script src="/lumi/runtime.js"></script>
<script type="module">
  const user = await lumi.auth.me()
  if (user.authenticated) {
    document.querySelector('h1').textContent = 'Welcome, ' + user.name
  }
</script>
```

For either server, browser code can also send `GET /lumi/auth/me` to the app’s own address. The response has three fields.

| Field | Meaning |
| --- | --- |
| `id` | Stable identifier for this person within this app. The draft and the published app give the same person different IDs. The published ID stays the same across updates. |
| `name` | Display name for the interface. It can change. |
| `authenticated` | Whether Lumi verified the person’s sign-in. |

A [custom server](#run-a-custom-server) can read `X-Lumi-User-Id` on requests through Lumi’s proxy. Use that header for the signed-in person’s ID, and ignore IDs supplied in form fields. Lumi keeps provider passwords and tokens out of the app.

The built-in storage and file APIs share all records and files with everyone who can open that app. Filtering a list in the browser still lets other visitors request those records. For a private task list, ask Lumi to enforce access in the backend.

> Give each person a private task list. Use a custom server and SQLite in `/data`. Check the signed-in person’s ID on every read, addition, edit, and deletion. Reject requests without an ID.

In local mode the response is `{"id":"local","name":"Local user","authenticated":false}` and Lumi omits the header. Pi’s test browser simulates a signed-in “Test user” with a fresh ID for each prompt.

## Save records and files

The built-in server opens `/workspace/index.html` when you visit the app. Load `/lumi/runtime.js` for storage, `/lumi/carbon.js` for Carbon controls, and `/lumi/echarts.js` for ECharts.

| Method | Result |
| --- | --- |
| `lumi.storage.get(key)` | Reads a value or returns `null` for a missing key. |
| `lumi.storage.read(key)` | Returns `{ value, version }`. Both fields are `null` for a missing key. |
| `lumi.storage.set(key, value, version)` | Saves a value that `JSON.stringify` can encode and returns its new version. |
| `lumi.storage.delete(key, version)` | Removes the record. |
| `lumi.storage.keys()` | Lists record keys. |
| `lumi.files.put(name, data)` | Saves a string or `Blob` under a name. |
| `lumi.files.get(name)` | Returns the file as a `Blob`. |
| `lumi.files.delete(name)` | Removes the file. |
| `lumi.files.list()` | Lists file names. |

The `version` argument protects one record from changes in another tab. Pass the version from `read` to `set` or `delete` to reject stale changes. Pass `null` to `set` to create a record only if the key is missing. Omit the argument to skip the check.

Lumi stores records and files in `/data/lumi-store.sqlite3`. The agent’s test browser uses a temporary database for these methods. Your preview uses the live database.

Pi’s shell commands and custom backends can change live records, even during a test. Use **Fork** to test against a separate copy of the project’s data. A fork can still affect external services it contacts.

## Save a task without overwriting another tab

Try this example in a new project with the built-in server. Ask Lumi to create the following two files in `/workspace`.

### Create the task form

In `index.html`, load the storage library before `tasks.js`. The button stays disabled until the list loads.

```html
<!doctype html>
<html lang="en">
<meta charset="utf-8">
<title>Tasks</title>
<form id="tasks">
  <label>Task <input name="task" required></label>
  <button disabled>Add task</button>
</form>
<p role="status"></p>
<ul></ul>
<script src="/lumi/runtime.js"></script>
<script type="module" src="./tasks.js"></script>
</html>
```

### Load the saved tasks

Start `tasks.js` with the code below. It reads the list and remembers the record version for the next save.

```js
const form = document.querySelector('#tasks')
const input = form.elements.task
const button = form.querySelector('button')
const status = document.querySelector('[role=status]')
const list = document.querySelector('ul')
let tasks, version

function show(task) {
  const item = document.createElement('li')
  item.textContent = task
  list.append(item)
}

try {
  const record = await lumi.storage.read('tasks')
  tasks = record.value ?? []
  version = record.version
  tasks.forEach(show)
  button.disabled = false
} catch (error) {
  status.textContent = error.message
}
```

### Save each new task

Append this handler to `tasks.js`. It clears the input only after the server accepts the change.

```js
form.onsubmit = async (event) => {
  event.preventDefault()
  const task = input.value.trim()
  if (!task || button.disabled) return
  button.disabled = true
  input.readOnly = true
  try {
    version = await lumi.storage.set('tasks', [...tasks, task], version)
    tasks.push(task)
    show(task)
    input.value = ''
    status.textContent = 'Saved'
  } catch (error) {
    status.textContent = error.message
  } finally {
    input.readOnly = false
    button.disabled = false
  }
}
```

### Check for conflicting edits

Open the same app in two tabs before adding a task. Both tabs now have the same record version.

1. In the first tab, add “Buy tea”.
2. In the second tab, add “Call Sam”. Check that the page reports “Changed in another window” and keeps your text in the input.
3. Copy “Call Sam” before reloading the second tab. Paste it back into the form and add it again.
4. Reload the first tab. You should see both tasks.

## Run a custom server

A custom server takes over the app’s routes and storage. Lumi still provides [the current user](#use-the-signed-in-persons-name) at `/lumi/auth/me`. The built-in storage and file APIs require the built-in server.

If your project contains `server.py` and a background worker in `worker.py`, create `/workspace/lumi.json` with these commands. Omit `jobs` if you only need the web server.

```json
{
  "start": "python server.py",
  "jobs": ["python worker.py"]
}
```

Lumi runs both commands from `/workspace` and logs their output to `/data/lumi-server.log`. A fork or published app runs its own jobs when its server starts. If two copies use the same external service, make sure a job can’t send the same request twice.

Use the environment variables that Lumi sets for each process.

| Variable | Value inside the VM | Purpose |
| --- | --- | --- |
| `HOST` | `0.0.0.0` | Address the server listens on |
| `PORT` | `8080` | Port the server listens on |
| `LUMI_DATA_DIR` | `/data` | Directory for records and uploads |

Lumi forwards requests from the app’s address to port `8080` inside the VM. Local apps use `http://<app-id>.localhost:7842/` by default. [Hosted apps](hosting.md#share-lumi-over-https) use HTTPS. Use relative URLs for fetch requests and `wss:` for WebSockets on HTTPS pages. Select **Open app in new tab** to see your project’s address.

- To run jobs between visits, [enable **Keep running when idle**](hosting.md#keep-one-app-running-or-change-its-network-access) separately for each copy. Jobs pause while their VM sleeps. Traffic to a [declared service can wake the VM](networking.md#wake-up-and-suspension).
- If your server reloads code on its own, set `"hmr": true`. Changes to `lumi.json` or files that Lumi watches for background jobs can still restart the processes.
- To call an external service or [connect to another app](networking.md), make the request from the VM. The browser can only connect to the app’s own address. Bundle client libraries locally.
- Start listening on `HOST` and `PORT` before you connect to another app. New `.lumi` aliases become available once Lumi saves the edit. Connect in the background or on demand and handle a failed connection at startup.

Lumi’s proxy removes the browser’s `Authorization` header before forwarding requests. Use [Connections](#connect-an-app-to-a-service) for service credentials.

## Publish a compiled app

Ask Pi to run the build in the draft for preview and to add `build` and `artifacts` to `lumi.json`. For example, a Rust server named `counter` can serve a website from `dist/`. This project includes a script called `build-site.sh` that creates the website.

```json
{
  "build": "cargo build --release && sh build-site.sh",
  "artifacts": ["target/release/counter", "dist/"],
  "start": "./target/release/counter"
}
```

When you publish, Lumi runs `build` as a regular user in a temporary copy of the saved source inside the draft VM. Relative paths start at the project root. The command has ten minutes and uses the draft’s tools and network settings. Install any dependencies the build needs in that copy, for example with `npm ci && npm run build`. The copy starts without the draft’s ignored files, including `node_modules` and previous build outputs.

Lumi adds the listed files and folders to the release. The published VM runs the [usual installation steps](#keep-dependencies-across-edits) and starts the app. It never needs to run `build`. A missing output or a failed build stops publication before the current app goes offline. Ask Pi to check `/data/lumi-build.log` in the draft.

- Use literal paths relative to the project root. Each folder includes its contents recursively. Lumi keeps executable permissions and relative links between declared outputs. Absolute paths, overlapping entries, links outside the outputs and special files are rejected.
- Declare only generated outputs. Lumi adds the paths to the draft’s local Git exclusions, where they stay even if you remove the declaration. Existing tracked files stay tracked. Updates replace entire artifact folders. Keep records and uploads in `/data`.
- Keep the total within 128 MiB and 20,000 files and directories. Lumi skips Git metadata and common private files such as `.env`, keys and SQLite databases inside artifact folders. Check that the build itself doesn’t embed secrets or private data in its output.
- With `build`, **Undo** and **History** rebuild the selected version in the draft. Publish again to update the shared app. If an update fails to start, Lumi can reopen the previous release with its saved artifacts.
- You can omit `build` to publish existing files from the draft, including ignored outputs. Ask Pi to regenerate these after a restore. Their contents can change between publishes of the same source version.

## Test a deployment before publishing

Pi can test its current edits before saving them. For a broker, try this request in chat.

> Test the deployment and check that the MQTT broker starts.

The test needs a [spare VM slot](hosting.md#manage-vm-capacity). If your draft and published app are both running, allow room for a third VM.

1. **Lumi builds in the draft.** The build command runs with the draft’s usual permissions. It can change draft data and contact services the draft can reach. Keep side effects out of build scripts.
2. **Lumi installs and starts the app in a fresh, offline VM.** This copy starts with empty `/data` and the default tools. It has no saved connections, private app routes, forwarded ports or access to the published VM. Setup commands that need downloads can fail here. [Bundle required files](#publish-a-compiled-app) during the build when possible.
3. **Lumi checks startup.** It checks named background jobs and declared TCP and UDP listeners, then sends `GET /` to port `8080`. An HTTP status from 200 through 499 passes, including a redirect or a 404. Lumi doesn’t follow redirects. Test the page and any service protocols separately.

Lumi discards the temporary VM after the test. The published app stays on its current release. Review the [deployment results](README.md#check-a-deployment) before deciding whether to publish.

## Keep dependencies across edits

During an edit, Pi installs packages directly in the project VM. They survive restarts and carry over to forks. A published app starts in a fresh VM. **Before publishing, ask Pi to record the dependencies and setup steps in the project root.** Lumi also uses these files when you select **Undo** or restore a version from **History**.

Only Pi can request Debian packages during a draft edit. The setup commands below run as a regular user, including on hosts with extended privileges enabled. If the app needs a shared library at runtime, ask Pi to bundle it with the app or build an executable that runs on the default image.

| File | What Lumi runs when you publish or restore code |
| --- | --- |
| `package.json` or `package-lock.json` | When either changes and the project declares packages, Lumi runs `npm ci` with a lockfile or `npm install` without one. |
| `requirements.txt` | When the file changes, Lumi runs `pip install -r requirements.txt`. |
| `lumi.json` | An `install` command overrides the defaults. Lumi runs it when you publish changed code. During a restore, it runs when the command or a dependency file changes. |

For projects with a separate frontend folder, use an `install` command such as `"cd frontend && npm ci && npm run build"`. Include every required setup step. For builds that require tools installed in the draft, [publish the outputs as artifacts](#publish-a-compiled-app). Lumi allows 35 seconds for installation, separate from the build. If installation fails, check `/data/lumi-server.log` in the affected VM.

If a restore or publication fails, Lumi can roll back the root `node_modules` directory and the Python virtual environment. For custom installs it also saves the root `dist`, `build`, and `.next` directories. Writes to other locations, including nested build directories and `/data`, can survive a rollback. Keep database migrations and requests to other services separate from package installation.

## Declare services in lumi.json

The following example uses a weather station and a dashboard. The station returns a fixed sample temperature over HTTP and UDP. Both VMs use their normal networking libraries. You can ask Pi to make these edits.

In the **weather station**, save this file as `/workspace/station.py`.

```python
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import socket
from threading import Thread

reading = b'{"celsius":21.5}'

class Station(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != "/temperature":
            return self.send_error(404)
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(reading)))
        self.end_headers()
        self.wfile.write(reading)

http = ThreadingHTTPServer(("127.0.0.1", 9000), Station)
Thread(target=http.serve_forever, daemon=True).start()
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
    udp.bind(("127.0.0.1", 9001))
    while True:
        query, sender = udp.recvfrom(65535)
        if query == b"temperature":
            udp.sendto(reading, sender)
```

Add the job and its two exports to the station’s `/workspace/lumi.json`. Keep any existing [server command or jobs](#run-a-custom-server). The page still uses port `8080`.

```json
{
  "jobs": ["python station.py"],
  "exports": {
    "temperature": { "protocol": "tcp", "port": 9000 },
    "reading": { "protocol": "udp", "port": 9001 }
  }
}
```

In the **dashboard**, add the following imports to `/workspace/lumi.json`. Replace both `<station-project-id>` values with the **App ID** from the station’s entry under **Drafts** in **Network**. Pi can look this up with [`discover_services`](development.md#use-the-project-mcp-server).

```json
{
  "imports": {
    "station": {
      "project": "<station-project-id>",
      "service": "temperature",
      "protocol": "tcp",
      "port": 19000
    },
    "sensor": {
      "project": "<station-project-id>",
      "service": "reading",
      "protocol": "udp",
      "port": 19001
    }
  }
}
```

An **export** names a service and its port in the receiving VM. An **import** gives that service a local name and port in the calling VM. Here, `station.lumi:19000` reaches the station’s port `9000`. The station can move to another port by changing the listener and its export together. The dashboard can keep using the same address.

- Keep the draft ID in `project` when publishing. Lumi resolves it to the published VM for published callers. A rename or a new fork won’t redirect the dashboard.
- Use up to 128 imports and 128 exports per app. Names can use 1–63 lowercase letters, digits or hyphens. Start and end with a letter or digit.
- Choose ports from 1024 through 65535. Lumi reserves `8080` for the web app and `40587` for its network bridge. Match the protocol on both sides. Two exports can share a port number if one uses TCP and the other uses UDP. Imports on different aliases can use the same local port.
- Services inside one VM can use `127.0.0.1` directly. Imports are for other projects. Private imports reach a service from a local address. If a service needs to identify callers, authenticate them in the application protocol.

**Start the web server first.** Lumi applies new imports only after it accepts the saved version. A new alias can still be missing while Pi edits and tests the app. Listen on `0.0.0.0:8080` before contacting other apps. Connect in the background or on the first request, and let the user try again if the other app is unavailable.

Use a regular `lumi.json` file up to 1 MiB. Invalid JSON, duplicate keys or an invalid declaration disable **all** imports and exports for that version. Lumi keeps the draft so you can ask Pi to fix it.

### Read the temperature over HTTP

Run this in a Node.js backend module in the dashboard VM. A browser page can call its own backend, which makes the request to the station. The `.lumi` name exists only inside the importing VM.

```js
const response = await fetch('http://station.lumi:19000/temperature')
if (!response.ok) throw new Error(`Station returned ${response.status}`)
const { celsius } = await response.json()
console.log(celsius)
```

The same TCP service model supports WebSockets and other protocols. An open connection keeps both VMs awake, even when the connection is idle. Close connections you no longer need.

### Read the temperature over UDP

This Python example sends one datagram and waits for the reply on the same socket. The timeout is an example client setting. Allow time for the other VM to start.

```python
import json
import socket

with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as client:
    client.settimeout(60)
    client.sendto(b"temperature", ("sensor.lumi", 19001))
    data, sender = client.recvfrom(65535)
    celsius = json.loads(data)["celsius"]
    print(celsius)
```

UDP sends individual packets to one receiver. Each datagram can carry up to 65,507 bytes. Broadcast and multicast are unavailable. The reply route expires after 15 seconds without traffic. The next datagram opens a new conversation.

For time-sensitive audio or control messages, wake the app before sending the first cue. A cold start can take several seconds. A forwarded UDP service accepts unicast packets sent to its address. Devices that rely on broadcast or multicast discovery need another way to find it.

Packets can arrive out of order or go missing. While the receiver wakes, the sender’s bridge holds up to 32 packets per conversation and 4 MiB across all conversations. It drops packets that exceed either limit.
