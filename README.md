# Lumi

Lumi is a self-hosted app builder for Linux. Describe what you want in chat, try the running app in your browser, and ask for changes alongside the live preview.

I started Lumi as a weekend homelab project and decided to share it as part of my portfolio.

Lumi ships as a single Rust executable. Each project gets a persistent Linux VM where the Pi coding agent edits files, installs dependencies, and runs the app. Git tracks code changes inside the VM. The host manages startup, suspension, and service connections between VMs over Iroh.

## Start Lumi

You need x86-64 Linux with KVM and the `lumi` executable. See [Build Lumi from source](docs/development.md#build-lumi-from-source) if you’re starting from this repository.

1. [Save your OpenAI key](docs/hosting.md#give-lumi-an-openai-key) or set `OPENAI_API_KEY` to enable chat. You can run existing apps without a key.
2. Run `./lumi doctor` and check for `KVM accessible`. If needed, [configure KVM access](docs/hosting.md#run-with-kvm-access).
3. Run `./lumi serve` and open [http://127.0.0.1:7842](http://127.0.0.1:7842).

Lumi stores the workspace in `.lumi` under the current directory. Start it from the same directory to reopen your projects.

**Sign-in is off by default.** Anyone who can reach the studio can open your projects, use saved connections, and make paid requests with your OpenAI key. To share Lumi, [serve the studio and apps over HTTPS](docs/hosting.md#share-lumi-over-https) with an OpenID Connect provider.

## Publish an app

Sign in, open your draft, and select **Publish**. Review any [forwarded ports](docs/hosting.md#forward-a-published-service) before confirming the version. Direct connections to these ports bypass Lumi sign-in.

Everyone signed in to the workspace can open the published app. It runs in a separate VM with its own data. Your draft stays private, and you decide when to publish updates. You can [check progress and diagnose a failed deployment](docs/README.md#check-a-deployment) or [roll back to a saved release](docs/README.md#roll-back-a-published-app). By default, everyone using the published app can read and change its built-in records and files.

## Documentation

- [How Lumi works](docs/README.md) covers the VM lifecycle, agent sessions, Git history, and publishing.
- [Hosting](docs/hosting.md) covers sign-in, [usage and costs](docs/hosting.md#how-lumi-estimates-costs), server settings, and backups.
- [App development](docs/apps.md) covers storage, custom servers, and credentials.
- [Networking](docs/networking.md) explains machine identity, Iroh transport, and how incoming traffic wakes a VM.
- [Building and testing Lumi](docs/development.md) covers the toolchain, tests, and source code.

## License

Lumi is available under the [MIT License](LICENSE).
