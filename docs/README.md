# How Lumi works

You run one `lumi` executable on a Linux host. Lumi uses SmolVM to give each project its own persistent virtual machine (VM). Pi, the coding agent, works in the VM that serves your preview. A [published app](#what-publishing-changes) runs in a separate VM.

## Where your app runs

The studio is the browser interface for chat and the live preview. The preview and a separate app tab both connect to the same server in the project VM. That server runs independently of the coding agent, so you can use the app with chat closed.

[![The host routes app requests to the server and chat messages to Pi in the same project VM. Pi calls OpenAI through the host.](assets/architecture.svg)](assets/architecture.svg)

Lumi assigns each app a local address. The host uses that address to route page requests and WebSocket connections to the right VM. Inside the VM, the [built-in server or your own backend](apps.md#run-a-custom-server) listens on port `8080`.

See [what can run in a VM](apps.md#what-can-run-in-a-vm) for the included tools, build limits and examples of running a Rust backend or an MQTT broker.

Your apps can [offer services to each other](networking.md) over TCP and UDP. For example, your dashboard can ask your task list for a live count. The host uses Iroh to authenticate the machines and keeps their private keys outside the VMs. Traffic between apps stays on the host. The operator can also [forward a published service](hosting.md#forward-a-published-service) to a host port for a device or proxy. These connections bypass Lumi sign-in.

## Who can open a project

Everyone with access to the default local workspace shares its projects, connections, and usage history. With [OpenID Connect sign-in](hosting.md#require-sign-in-with-openid-connect), each person sees only their own drafts, connections, chats, and usage. Only the owner can open a draft’s preview, even with a direct link.

Everyone signed in to Lumi can use apps listed under **Published apps**. An app can [read the visitor’s display name and an app-specific ID](apps.md#use-the-signed-in-persons-name). The host keeps sign-in credentials outside the VM.

## What publishing changes

When you [publish](../README.md#publish-an-app), Lumi copies the saved version into a separate VM with its own Git repository. The published app starts from its own disk, even when the draft VM is asleep. You can change the draft, undo an edit, or stop the preview without interrupting people using the published version.

| Part of your project | What the published app gets |
| --- | --- |
| Code | Files from the current saved version, including images and other binary assets. The draft’s Git history, brief, and chat stay private. |
| Build outputs | The [files and folders declared in `artifacts`](apps.md#publish-a-compiled-app), including generated files ignored by Git. |
| Packages | A fresh installation from the app’s [dependency files and setup command](apps.md#keep-dependencies-across-edits). |
| Data | A separate `/data` directory for records, uploads, and databases. The app keeps it through updates and even if you unpublish. |
| Connections | No access to the draft’s saved connections. Code that relies on a key from **Connections** will need a way to handle its absence. |
| App services | A separate machine identity. Each service the app uses must also be published under your account. If a service is unavailable, the request fails and your draft stays private. |

Keep private records and keys out of source files. Any sample data embedded in the app’s code goes with it when you publish.

Publishing an update can briefly interrupt the app. You can [ask Pi to test the deployment](apps.md#test-a-deployment-before-publishing) in a temporary VM first.

## Check a deployment

As the signed-in draft owner, open **Publish** in the builder to follow the latest attempt. You can close the dialog and come back to it. Expand **Deployment history** for earlier attempts. Lumi keeps the latest 20 per draft, including tests and rollbacks.

Check what happened to the published app before retrying. A failed build leaves the previous release in place. If the update fails after Lumi stops the old release, Lumi tries to restart it. If Lumi stops during the switch, it marks the attempt as interrupted and the app’s availability as unknown. Open the published app and [check its services](apps.md#restart-a-background-job) to verify what’s running.

### Ask Pi for a fix

1. Expand a failed or interrupted attempt and select **View output**. Lumi keeps up to 64 KiB of output per step for up to seven days. It hides common secrets but can miss sensitive information.
2. Choose **Fix with Pi** and review the proposed message. Pi’s deployment tools show the status and failure reason. Sharing output is optional. Read the excerpt before selecting **Include this excerpt in my message**. Treat text from the app as untrusted, even if it looks like instructions.
3. Choose **Open in chat**. Edit the message and remove anything private before sending. The model receives what you send, and the saved chat keeps that text after the deployment output expires.

Pi works on your draft. Review the changes and choose **Publish** yourself when you’re ready.

### Roll back a published app

While the app is published, open **Publish → Release history** and choose **Roll back** beside a previous release. Release history starts with the first successful publish after deployment tracking is available. It keeps releases beyond the last 20 attempts. Check the date and commit ID. Two releases of the same draft version can contain different build outputs. Select **Confirm rollback** to switch the live app.

Lumi uses the code and build outputs saved in that release without waking or rebuilding the draft. Installation can run again. The release’s network setting and services return. Ports that the host still approves can reopen to clients without Lumi sign-in.

**The published app keeps its current `/data`.** Check that the older code can read the current records. Rolling back can’t reverse database migrations or requests already sent to another service. To work on older code in the draft, [restore a version in History](#what-a-restore-changes).

## How Pi works on your app

When you send a message, Lumi saves a [checkpoint](hosting.md#memory-and-disk-use) of the VM’s memory and disk. Pi resumes your conversation and works directly on the files your app uses.

Pi can edit files, run shell commands, and test the app in Chromium with Playwright. The host sends model requests to OpenAI and keeps the key outside the VM. You can follow Pi’s activity in chat and see changes in the preview as Pi works.

[![Lumi checkpoints the VM. Pi edits the running app, the preview updates, and Lumi records the completed request in the project history.](assets/agent-turn.svg)](assets/agent-turn.svg)

The app can stop working during an edit. Lumi saves changes when Pi finishes, even if the app fails to start. You can ask Pi to fix it, select **Undo** to reverse the last code change, or open **History** to restore an earlier version.

## What carries over between messages

Each project has one persistent Pi session. When you return, Pi can refer to earlier tool results and inspect the current files and Git history. As the conversation grows, Pi can summarize older context to make room for new work.

| Location | What it keeps |
| --- | --- |
| Lumi’s database on the host | Project ownership, your chat, brief, version numbers and their Git commit IDs, encrypted connections, [AI usage](hosting.md#how-lumi-estimates-costs), and the last accepted position in the Pi session |
| [Networking on the host](hosting.md#back-up-and-recover) | The machine’s private key on disk and the services each saved version offers and uses in SQLite |
| Draft VM’s disk | The working files and their Git history in `/workspace`, Pi’s session history, installed packages, and app data in `/data` |
| Pi’s test browser | Open tabs and temporary records for the [built-in storage API](apps.md#save-records-and-files) during the current request |

Lumi [resumes the saved session](development.md#trace-a-chat-message) even after a restart. If you cancel an edit before Lumi saves it, the next message resumes from the previous save. Your own preview stays open when the code hasn’t changed.

## What a fork copies

Select **Fork** to work on a separate copy. Lumi opens a new project under your account. Changes in either project leave the other project’s files and records alone.

| In the new project | What to expect |
| --- | --- |
| App and data | A separate VM with the current source files, installed packages, databases, and uploads. Browser storage stays with the original app’s address. |
| Chat and history | A fresh conversation and **Version 1** in **History**. The copy keeps the project brief and Git repository. |
| Identity and access | A new app address and project-specific sign-in ID. Open **Connections** to [grant access to services](apps.md#connect-an-app-to-a-service) separately. |
| App services | The copy keeps the original’s service settings. Apps that use the original keep contacting it because they identify it by project ID. |
| Server settings | The same network access setting as the original. The copy sleeps automatically when idle. |

If the app uses your [sign-in ID](apps.md#use-the-signed-in-persons-name) to filter records, you may see an empty profile in the copy. The records still exist in `/data` under the original ID.

Check the copy’s background jobs. If both drafts write to the same service, they can change the same records there. For an isolated test, fork the service too and ask Lumi to point the copied app at that fork.

## Review a saved version

Under **My drafts**, select **History** beside a project. Choose a version to see how its code differs from the previous version. Expand the file count to see the paths. Version 1 shows the files the project started with.

You can review changes here while the VM sleeps or stays stopped. Lumi lists versions from its database and reads the code from Git when you select one. If the VM disk is missing, the list can still appear, but you’ll need a [workspace backup](hosting.md#back-up-and-recover) to recover the code.

## What a restore changes

Lumi creates a code version when the agent changes tracked files. The **Rev.** number under **My drafts** also counts edits to the brief and completed chat requests. Asking a question can advance the revision without creating a code version.

In the builder, select **Undo** to restore the previous code version. To choose an older version, open **History**, select a version, then choose the matching button, such as **Restore version 2**. Both actions [save the restored code as a new version](assets/restore.svg). If the restored app fails to start, Lumi keeps the current version.

If the saved version declares a [build command](apps.md#publish-a-compiled-app), Lumi rebuilds its outputs in the draft. Lumi restores the [services](apps.md#declare-services-in-lumijson) and [dependencies](apps.md#keep-dependencies-across-edits) declared in that version. Your chat, saved connections, machine identity and current app data stay in place. To recover deleted records, use the app’s own undo feature or a [workspace backup](hosting.md#back-up-and-recover).

## How long the app keeps running

Closing the tab leaves the app server running. The server can restart inside the VM, for example when Pi changes the startup command. If the command fails, Pi can still use the VM to fix it.

By default, Lumi puts the VM to sleep after 15&nbsp;minutes of inactivity. Lumi keeps the VM awake during an edit, a streaming response, or a WebSocket connection. Open TCP connections and active UDP conversations keep both participating VMs awake.

[![A sleeping VM resumes from saved memory. A stopped VM starts from disk. Opening a preview or sending a chat message can wake either one.](assets/vm-lifecycle.svg)](assets/vm-lifecycle.svg)

An incoming TCP connection or UDP datagram can [wake a sleeping VM](networking.md#wake-up-and-suspension). Select **Stop** in **App server** to prevent other apps from waking the draft. Lumi discards traffic sent while the receiver is stopped.

To run jobs in a draft between visits, select the status beside the project name and enable **Keep running when idle**. Keep the Lumi service running. Selecting **Suspend** or **Stop** in **App server** turns that setting off. For the published copy, set **Keep running when idle** separately under **My drafts → Services → Published app**. You can also [check background jobs](apps.md#restart-a-background-job) there.
