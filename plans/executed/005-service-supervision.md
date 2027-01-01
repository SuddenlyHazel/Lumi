# Keep background services running in Lumi

**Status** · Completed 2027-01-01 · LUMI-005

**Requested model thinking level** · Extra high. A retry can race with suspension, a release update or a new client connection. The guest and host must agree on which processes can restart, which release is live and who holds the VM slot.

## What should work

Publish an MQTT broker and a small dashboard in one app. Choose **Keep running when idle** for the published app, close the browser and restart Lumi. The broker should be listening before the first sensor connects. If it crashes, Lumi should restart just the broker. If it keeps failing, the owner should see why, even while the dashboard works.

Two independent choices make this possible.

| Choice | Who makes it | What it controls |
| --- | --- | --- |
| Restart a job when it exits | The app author or Pi, in `lumi.json` | Which processes Lumi supervises while the VM runs |
| Keep the published app running | The owner, in the studio | Whether Lumi reserves a VM slot, starts the published copy on host startup and skips automatic sleep |

Keep both opt-in. A draft can sleep while its published copy runs. Jobs pause when their VM sleeps. An incoming connection can still wake an on-demand app. Publishing an app must never let its code reserve a permanent slot.

## 1. Define which jobs should restart

Today [the guest server](../../guest/serve.py) launches each command in `jobs` once per server start. If a job exits, the server logs the exit and continues serving HTTP. Preserve this behavior for string entries, since repeating a completed import or notification could duplicate real work.

The proposed format lets an author opt in with a named job. This example assumes the app supplies a foreground broker executable that listens on `0.0.0.0:1883`, authenticates clients and writes persistent state under `/data`.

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

- Require a unique job name, a nonempty command and the explicit restart policy. Reject unknown options, duplicate names and references to missing or non-TCP exports before starting any children. Test mixed lists and update the fixtures.
- `tcpExport` is optional. Without it, report whether the process runs. With it, also check whether the job has opened the declared listener. The export remains subject to the existing private routing and host forwarding rules.
- Teach [Pi](../../guest/pi.mjs) to distinguish a long-running service from a task that should finish. Keep the existing web server on port 8080. Document that an app must tolerate restarts and clients may need to reconnect.

**Pass when** an existing job that exits successfully runs once, while a named broker that exits unexpectedly qualifies for restart even with exit code zero.

## 2. Supervise the job inside the VM

Extend [guest/serve.py](../../guest/serve.py) so recovery works with the studio closed and while other clients hold connections. Keep one supervisor per app server. The host continues to manage the VM.

1. Track the job and its children as a process group. Give them time to shut down, then terminate any stragglers before starting a replacement. Cancel pending retries during refresh, rollback, stop, unpublish and shutdown. A delayed retry must never revive an old release or leave a second broker behind.
2. For a job with a TCP check, allow up to 20 seconds to bind. Use the [guest socket table](../../guest/network.py) without sending traffic. Check that the listener belongs to the job or its children. A different process on the same port must not pass. Report **Listening** only while the socket exists. Use a real client to verify MQTT delivery in the acceptance test.
3. On unexpected exit, failure to bind or sustained loss of the listener, retry after 1, 2 and 4 seconds. Allow three retries per job, then mark it **Failed**. Reset the budget after 60 seconds of continuous success or an explicit owner retry. Allow 5 seconds for a lost listener to return. Test the timing with a controlled clock.
4. Keep HTTP and sibling jobs running during recovery. A failed job alone must never trigger a whole-VM reboot. Separate job status from the existing web health check in [src/vm.rs](../../src/vm.rs). Preserve editing access to broken drafts.
5. During a new publication or update, require declared TCP checks to pass within a shared 20-second startup window before accepting the release. Use the existing [release failure path](../../src/machines/publishing.rs) if they fail. On an ordinary boot of an accepted release, show a failed job and allow repair without repeatedly rebooting the VM.

**Pass when** killing the broker leaves the dashboard and a second job running with unchanged process IDs. A broken broker stops retrying. Publishing a version whose broker never binds cannot replace the last working release.

## 3. Give the published copy its own lifecycle

[Startup](../../src/machines/storage.rs) currently selects only always-on drafts. [Starting a release](../../src/machines/publishing.rs) also resets its preferences. Reuse the existing per-VM settings file, startup reservations and [capacity checks](../../src/machines/capacity.rs).

| Event | Expected behavior |
| --- | --- |
| First publish | Default to on demand, regardless of the draft setting. |
| Owner enables **Keep running when idle** | Reuse or acquire one slot, start the active publication and persist the choice. On failure, undo the attempted change and explain why. |
| Lumi restarts | Reserve slots before admitting other work. Include only drafts and active publications with **Keep running when idle** enabled. Start each once from its own disk. Count both against the configured maximum. |
| Owner disables the setting | Return to the regular idle policy. Leave active connections intact. Release the slot when the VM stops or sleeps. |
| Update or failed update | Preserve the published setting, identity, disk and single reservation across replacement or recovery. Keep the existing network setting rules. |
| Unpublish | Revoke access, close forwarded ports, clear automatic startup and retire the worker before releasing its slot. Keep the disk. Publishing again defaults to on demand. |

Serialize these changes with publishing and retirement. Recheck the active publication under its lifecycle lock. Ignore stale preferences for inactive releases, including after an interrupted unpublish. Preserve the existing safeguard against lowering the host limit below the total reserved count. Failed boots must neither leak capacity nor admit a second VM into an occupied slot.

**Pass when** an unattended published app survives a host restart and the idle timeout with no clients. Its draft can remain stopped. At capacity an owner can still disable the setting or unpublish without starting the draft.

## 4. Show the owner what failed

- Add **Services** beside **History** in **My drafts**, with separate **Draft** and **Published app** views. Link to the same controls from [App server](../../web/src/RuntimePanel.svelte) and [Publish](../../web/src/PublishDialog.svelte). Let the owner disable automatic startup or unpublish here without opening the builder. Show that keeping a published app running uses one VM slot.
- Show VM state, web server status and each job separately. Include the last exit reason, retry count, next retry and a **Retry** action for a failed job. For example, “The dashboard is running. The broker stopped after three retries. Port 1883 is already in use.” Only show a specific cause when observed.
- Provide a bounded list of recent start, exit and retry events with timestamps. Keep raw output in `/data/lumi-server.log`. Omit command lines, environment values, client payloads and raw output from the studio API and host logs.
- Add owner-checked project routes in [src/http.rs](../../src/http.rs). Resolve the published VM through the owned draft. Reject stale actions after a release or supervisor change. Use a bounded status read from an already running VM. Reading status must never wake a VM, extend its idle timer or hold a traffic lease. Show **Sleeping**, **Stopped** or **Status unavailable** when a fresh reading is impossible.

**Pass when** the owner can diagnose and retry a failed broker without restarting the dashboard. Another signed-in user can still use the published app but cannot inspect its jobs or change its settings.

## 5. Verify with a real MQTT client

Use a disposable workspace, the existing two-account sign-in fixture and a loopback-only host port. Supply a pinned test broker and client as test fixtures. Keep the VM test independent of package downloads, external devices, OpenAI and the live workspace.

1. Publish the example, approve forwarding and enable **Keep running when idle**. Stop the draft, disconnect all clients and restart Lumi. Prove the published VM starts before any request. Wait past the idle timeout without polling the app.
2. Connect through the forwarded port. Reject an unauthenticated client. Have an authenticated subscriber receive a unique reading from a second client. Publish a retained reading and confirm the broker persists it under `/data`.
3. Kill the broker with the studio closed. Confirm the guest restarts it, reconnect and exchange another reading. Force repeated exits and a missing listener. Verify bounded retries, the owner’s failure details and manual recovery.
4. Publish a working update and verify the retained reading, app address, forwarding and runtime setting survive. Try an update with a broken broker. Check that Lumi reopens the previous release and a fresh message gets through. Code recovery cannot undo writes already made to `/data`.
5. Disable always-on, verify sleep and wake through MQTT, then unpublish during a pending retry. Restart Lumi and verify the port stays closed, the slot is free and the old job never returns.

Add guest process tests, Rust lifecycle and authorization tests, and Playwright coverage for the owner controls, capacity races and inactive publications. Register the MQTT scenario in `make test-vm`. Run `make verify`, `make smoke` and `make test-vm` on a KVM host, then separately run `./scripts/cargo test --locked --no-default-features`. Record results and any skipped checks here during execution.

Update the app and hosting guides, the development test instructions and the lifecycle and publishing diagrams. Include the distinction between a forwarded port, a listening process and a successful MQTT exchange.

## Scope limits

This proposal covers one Lumi host. It excludes a bundled production broker, language toolchains, build timeout changes, scheduled jobs, arbitrary health scripts, protocol-specific health checks in Lumi, a general log viewer and uninterrupted connections during updates. It adds no new public listener or automatic port approval.

The proposed retry timings and listener deadline are initial defaults for review. The main product decision is to reject an update when a job with an explicit TCP check cannot start, even if the web page works.

## Execution record

- Approved 2027-01-01. Goal `01a2cee4-2def-7e50-acd2-a0ea8b6d1a41` links this plan and its acceptance criteria. Prioritize focused checks and the MQTT scenario.
- Implemented opt-in named jobs, group cleanup, listener ownership checks and publication recovery in `412ca7d` and `21aca4a`. String commands keep their original one-shot behavior. The status protocol allows 128 jobs and the last five events per job.
- Added independent published VM reservations, startup, owner authorization and stale-action checks in `959d73f`. Added the two Services views, Retry, Keep running when idle and Unpublish in `64837a7`. Reading status does not start a VM or renew a traffic lease.
- Added the [MQTT scenario](../../web/tests/services.spec.ts) to `make test-vm` in `1596821`. Updated the guides and diagrams in `efbe4f4`.

### Verification on 2027-01-01

| Check | Result |
| --- | --- |
| `make verify` | Passed after formatting the new Playwright file. 122 Rust, 64 guest, 5 Pi and 33 browser tests passed. Two Rust transport tests were ignored and 16 opt-in browser tests skipped. Formatting, Clippy and Svelte checks passed. |
| Guest supervision | Passed. Killing a supervised process left the dashboard and sibling in place. Controlled-clock tests covered 1, 2 and 4 second retries, timeout, loss, ownership, budget reset, one-shot behavior and stale retries. |
| Startup and owner controls | Passed. Rust tests checked inactive publications, combined capacity, stale releases and filtered diagnostics. Browser tests exercised both views, Retry and Unpublish. |
| VM smoke | Passed on KVM, including publication and release restart. |
| MQTT on KVM | Passed in 3.2 minutes. The published VM started unattended with the draft stopped, stayed awake at the one-VM limit, denied the second account access to controls, refused bad MQTT credentials and delivered a retained reading between two clients. The broker recovered from a crash, exhausted its retry budget and recovered on owner retry. A working update kept the reading and setting. A missing listener rejected the next update and the previous release served the reading. MQTT woke the sleeping VM. Unpublishing during backoff closed the port and freed the slot across restart. |
| `./scripts/cargo test --locked --no-default-features` | Passed all 48 tests. Rebuilt the default executable afterwards. |
| Diagrams and guides | Both diagrams opened and exported in Excalidraw. No missing bindings, label overlaps or text reflow. Checked the local documentation links. |

The first KVM run encountered a temporary HTTP 503 during cold startup. The test now waits through that response while observing lifecycle changes. Other unexpected responses still fail the test.

To keep verification focused, skipped the remaining `make test-vm` scenarios. After the KVM pass, tightened status timeouts, one-shot cleanup and event reporting, and added assertions for an unchanged supervisor and fresh MQTT deliveries. Verified those changes with the guest suite and a local run of the bundled broker and clients. The entire KVM scenario was not repeated after those refinements.
