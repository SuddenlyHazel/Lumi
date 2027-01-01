//! Runtime commands execute in an env-cleared copy of Lumi. The independent
//! VM lifetime belongs to the project, never to an ACP conversation.
use crate::prelude::*;
use crate::project_error::ProjectError;
use flate2::read::GzDecoder;
use smolvm::{
    agent::ExecEvent,
    embedded::{EmbeddedRuntime, ExecOptions, ExecSessionOptions, MachineSpec},
};
use std::{
    env, fs,
    io::{self, BufReader, Read, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{ChildStdout, Command, ExitCode, Stdio},
    time::Duration,
};

mod branches;
pub(crate) use branches::reap;
pub(crate) mod cli;
mod packages;
pub(crate) use packages::Packages;
mod protocol;
mod secrets;

pub use protocol::{BootReceipt, Operation};

const BUNDLE: &[u8] = include_bytes!("../target/smolvm-1.46.5-linux-x86_64.tgz");
const RELEASE: &str = concat!("smolvm-1.46.5-", env!("LUMI_TOOLS_ID"));
unsafe extern "C" {
    static _binary_target_lumi_tools_tar_zst_start: u8;
}

fn tools() -> &'static [u8] {
    // SAFETY: build.rs links this exact, immutable archive into .rodata and
    // computes the length from the same file in the same build.
    unsafe {
        std::slice::from_raw_parts(
            std::ptr::addr_of!(_binary_target_lumi_tools_tar_zst_start),
            env!("LUMI_TOOLS_BYTES")
                .parse()
                .expect("build.rs supplies the guest archive length"),
        )
    }
}

pub(crate) const VCPUS: u8 = 2;
pub(crate) const MEMORY_MIB: u32 = 2048;

pub fn status() -> &'static str {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
    {
        Ok(_) => "KVM accessible",
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "/dev/kvm missing",
        Err(_) => "/dev/kvm unavailable to this user",
    }
}

pub fn prepare(root: &Path) -> Result<PathBuf> {
    smolvm::platform::linux::check_kvm_available()?;
    let root = root.canonicalize()?.join("machines");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    let bundle = root.join(RELEASE);
    if !bundle.is_dir() {
        let tmp = tempfile::Builder::new()
            .prefix("install-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&root)?;
        tar::Archive::new(GzDecoder::new(BUNDLE)).unpack(tmp.path())?;
        let dest = tmp.path().join("agent-rootfs/opt/debian");
        fs::create_dir_all(&dest)?;
        let mut archive = tar::Archive::new(zstd::stream::read::Decoder::new(tools())?);
        archive
            .unpack(&dest)
            .context("extract the bundled development environment")?;
        if let Err(err) = fs::rename(tmp.path(), &bundle)
            && !bundle.is_dir()
        {
            return Err(err.into());
        }
    }
    Ok(root)
}

pub fn worker(root: &Path, id: MachineId, action: Operation) -> Command {
    let bundle = root.join(RELEASE);
    let mut command = Command::new(env::current_exe().expect("Lumi executable"));
    command
        .arg("_machine")
        .arg(id.to_string())
        .arg(<&str>::from(action))
        // Guest programs and runtime errors may print project contents.
        // Only the offline smoke command opts into these diagnostics.
        .stderr(Stdio::null())
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("PATH", "/usr/bin:/bin")
        .env("XDG_CACHE_HOME", root.join("c"))
        .env("XDG_DATA_HOME", root.join("d"))
        .env("SMOLVM_DATA_DIR", root.join("d"))
        .env("SMOLVM_LIB_DIR", bundle.join("lib"))
        .env("SMOLVM_AGENT_ROOTFS", bundle.join("agent-rootfs"));
    command
}

fn guest(args: &[&str]) -> Vec<String> {
    [
        "chroot",
        "/opt/debian",
        "/usr/bin/setpriv",
        "--reuid=1000",
        "--regid=1000",
        "--clear-groups",
        // Installed tools must not confer privileges on Pi or an app,
        // including after a fork or a return to standard mode.
        "--no-new-privs",
        "/usr/local/bin/lumi-env",
        "/usr/bin/env",
    ]
    .into_iter()
    .chain(args.iter().copied())
    .map(String::from)
    .collect()
}

fn exec(rt: &EmbeddedRuntime, name: &str, cmd: Vec<String>) -> Result<Vec<u8>> {
    let (code, out, err) = rt.exec_with_options(
        name,
        cmd,
        ExecOptions {
            timeout: Some(Duration::from_secs(100)),
            ..Default::default()
        },
    )?;
    if code != 0 {
        eprintln!(
            "Guest command exited {code}: {}",
            String::from_utf8_lossy(&err[..err.len().min(1300)])
        );
        bail!("Guest command failed (exit {code}).");
    }
    Ok(out)
}

// These modules and the privileges of running processes survive a warm
// resume. Check both before replacing files, so changes force a cold boot.
fn guest_launch() -> String {
    guest(&[]).join("\0")
}

const RESIDENT_MODULES: &[(&str, &[u8])] = &[
    ("network.py", include_bytes!("../guest/network.py")),
    ("publication.py", include_bytes!("../guest/publication.py")),
    ("supervision.py", include_bytes!("../guest/supervision.py")),
    ("serve.py", include_bytes!("../guest/serve.py")),
];

fn install(rt: &EmbeddedRuntime, name: &str) -> Result<()> {
    exec(
        rt,
        name,
        vec![
            "/bin/sh".into(),
            "-c".into(),
            include_str!("../guest/boot.sh").into(),
        ],
    )?;
    const FILES: &[(&str, &[u8])] = &[
        ("artifacts.py", include_bytes!("../guest/artifacts.py")),
        ("agent.mjs", include_bytes!("../guest/agent.mjs")),
        ("pi.mjs", include_bytes!("../guest/pi.mjs")),
        ("project.py", include_bytes!("../guest/project.py")),
        ("browser.cjs", include_bytes!("../guest/browser.cjs")),
        ("carbon.js", include_bytes!("../web/dist/runtime/carbon.js")),
        (
            "echarts.js",
            include_bytes!("../web/dist/runtime/echarts.js"),
        ),
    ];
    let launch = guest_launch();
    let signature = ("guest-launch", launch.as_bytes());
    for (file, data) in FILES.iter().chain(RESIDENT_MODULES).chain([&signature]) {
        rt.write_file(
            name,
            &format!("/opt/debian/opt/lumi/{file}"),
            data.to_vec(),
            Some(0o644),
        )?;
    }
    Ok(())
}

fn server(rt: &EmbeddedRuntime, name: &str, action: &str) -> Result<Vec<u8>> {
    exec(
        rt,
        name,
        guest(&["python3", "-I", "/opt/lumi/serve.py", action]),
    )
}

fn stop_connected(rt: &EmbeddedRuntime, name: &str) -> Result<()> {
    let _ = server(rt, name, "stop");
    rt.sync_machine(name)?;
    rt.stop_machine(name)?;
    Ok(())
}

fn resume_compatible(read: impl Fn(&str) -> Option<Vec<u8>>) -> bool {
    // The package lock ships in the tools bundle and is never overwritten here.
    read("package-lock.json").as_deref()
        == Some(include_bytes!("../guest/package-lock.json").as_slice())
        && read("guest-launch").as_deref() == Some(guest_launch().as_bytes())
        && RESIDENT_MODULES
            .iter()
            .all(|&(file, expected)| read(file).as_deref() == Some(expected))
}

const DEPLOYMENT_TEST: &str = "lumi.deployment-test";

/// A fresh guest starts with only loopback. Drafts and publications opt in
/// to the network device and host forwarding separately.
fn machine_spec(name: &str) -> MachineSpec {
    let mut spec = MachineSpec {
        name: name.into(),
        persistent: true,
        detached: true,
        ..Default::default()
    };
    spec.resources.memory_mib = MEMORY_MIB;
    spec.resources.cpus = VCPUS;
    spec.resources.no_workspace = true;
    spec.resources.network = false;
    spec
}

fn boot_test(rt: &EmbeddedRuntime, name: &str) -> Result<()> {
    // Never reconnect an existing disk. Keep the label until SmolVM has
    // stopped and deleted the guest, including after a host interruption.
    let mut spec = machine_spec(name);
    spec.labels.insert(DEPLOYMENT_TEST.into(), "true".into());
    rt.create_machine(spec)?;
    rt.connect_or_start_machine(name)?;
    install(rt, name)?;
    // Normally the network bridge populates this file when it starts.
    exec(
        rt,
        name,
        guest(&["cp", "/opt/lumi/hosts-base", "/run/lumi/hosts"]),
    )?;
    Ok(())
}

fn boot(
    rt: &EmbeddedRuntime,
    name: &str,
    online: bool,
    bindings: secrets::Bindings,
    published: bool,
    create: bool,
) -> Result<ExitCode> {
    let record = rt.machine_record(name)?;
    if (record.is_none() && !create) || (record.is_some() && !crate::repository::has_disk(name)) {
        return Ok(ExitCode::from(MISSING_SOURCE));
    }
    if let Some(r) = &record {
        ensure!(
            !r.labels.contains_key(DEPLOYMENT_TEST)
                && r.labels.contains_key("lumi.published") == published,
            "Wrong machine role"
        );
    }
    if record.is_none() {
        let mut spec = machine_spec(name);
        spec.forkable = true;
        spec.resources.network = true;
        spec.resources.network_backend = Some(smolvm::network::NetworkBackend::VirtioNet);
        spec.resources.block_private = Some(vec![]);
        if published {
            spec.labels.insert("lumi.published".into(), "true".into());
        }
        rt.create_machine(spec)?;
    }
    if record
        .as_ref()
        .is_some_and(|r| r.paused_checkpoint.is_some())
    {
        rt.resume_machine_detached(name)?;
    }
    if rt.is_running(name) {
        rt.connect_machine(name)?;
        let compatible = resume_compatible(|file| {
            rt.read_file(name, &format!("/opt/debian/opt/lumi/{file}"))
                .ok()
        });
        if !compatible {
            stop_connected(rt, name)?;
        }
    }
    bindings.start(rt, name, online)?;
    install(rt, name)?;
    // These nonces pair this boot with its forwarded socket. A copied
    // disk or resumed checkpoint must never reuse a previous pairing.
    let client = uuid::Uuid::new_v4().simple().to_string();
    let server = uuid::Uuid::new_v4().simple().to_string();
    rt.write_file(
        name,
        "/opt/debian/opt/lumi/network-auth",
        format!("{client} {server}").into_bytes(),
        Some(0o644),
    )?;
    exec(
        rt,
        name,
        guest(&["python3", "-I", "/opt/lumi/network.py", "start"]),
    )?;
    let ports = rt
        .machine_record(name)?
        .context("missing machine")?
        .live_allocated_ports();
    let forward = |guest_port| -> Result<u16> {
        match ports.iter().find(|(_, guest)| *guest == guest_port) {
            Some((port, _)) => Ok(*port),
            None => Ok(rt.publish_atomic(name, guest_port)?),
        }
    };
    let receipt = BootReceipt {
        port: forward(8080)?,
        network: crate::network::Route {
            port: forward(40587)?,
            ingress: published
                .then(|| smolvm::network::ingress::Endpoint::for_machine(name))
                .transpose()?,
            client,
            server,
        },
    };
    println!("{}", serde_json::to_string(&receipt)?);
    Ok(ExitCode::SUCCESS)
}

pub fn operation(id: MachineId, action: Operation) -> Result<ExitCode> {
    ensure!(
        env::var_os("SMOLVM_AGENT_ROOTFS").is_some(),
        "internal VM worker"
    );
    let rt = smolvm::embedded::runtime()?;
    let name = id.vm_name();
    let name = &name;
    match action {
        Operation::Boot | Operation::Offline => {
            let (bindings, create) = secrets::Bindings::read()?;
            return boot(
                &rt,
                name,
                action == Operation::Boot,
                bindings,
                false,
                create,
            );
        }
        Operation::BootRelease => {
            #[derive(Deserialize)]
            struct BootRelease {
                network: bool,
                create: bool,
            }
            let request: BootRelease = serde_json::from_reader(io::stdin().take(128))?;
            return boot(
                &rt,
                name,
                request.network,
                secrets::Bindings::default(),
                true,
                request.create,
            );
        }
        Operation::BootTest => boot_test(&rt, name)?,
        Operation::DiscardTest | Operation::DiscardRelease => {
            if let Some(record) = rt.machine_record(name)? {
                let role = if action == Operation::DiscardTest {
                    DEPLOYMENT_TEST
                } else {
                    "lumi.published"
                };
                ensure!(record.labels.contains_key(role), "Wrong machine role");
                rt.delete_machine(name)?;
            }
        }
        Operation::Checkpoint => println!("{}", branches::checkpoint(id, name)?),
        Operation::Fork => println!("{}", branches::fork(&rt, id, name)?),
        Operation::DiscardFork => branches::discard_fork(&rt, name)?,
        Operation::CheckRecovery => branches::check_recovery(&rt, id)?,
        // The host holds the exclusive workspace lock. Stop detached guests
        // from a crashed process before accounting for new boots. Sleeping
        // guests retain their checkpoint and need no reservation.
        Operation::Reconcile | Operation::ReconcileTests => {
            for record in rt.list_machines()? {
                if !record.name.starts_with("lumi-") {
                    continue;
                }
                if record.labels.contains_key(DEPLOYMENT_TEST) {
                    rt.delete_machine(&record.name)?;
                } else if action == Operation::Reconcile && rt.is_running(&record.name) {
                    rt.connect_machine(&record.name)?;
                    stop_connected(&rt, &record.name)?;
                }
            }
        }
        Operation::Pause => {
            rt.connect_machine(name)?;
            rt.pause_machine(name)?;
        }
        Operation::Stop | Operation::StopRunning => {
            let record = rt.machine_record(name)?;
            let paused = record
                .as_ref()
                .is_some_and(|r| r.paused_checkpoint.is_some());
            if record.is_some() {
                if action == Operation::Stop && paused {
                    rt.resume_machine_detached(name)?;
                }
                if rt.is_running(name) {
                    rt.connect_machine(name)?;
                    stop_connected(&rt, name)?;
                }
            }
            if action == Operation::StopRunning {
                // Report a retained checkpoint without resuming it. The pool
                // must acquire a slot before it can flush a paused guest.
                println!("{paused}");
            }
        }
        Operation::InstallPackages => return packages::install(&rt, name),
        Operation::Agent => {
            rt.connect_machine(name)?;
            return relay(
                &rt,
                name,
                guest(&["flock", "-o", "/workspace", "node", "/opt/lumi/agent.mjs"]),
                Duration::from_mins(30),
            );
        }
        Operation::ReadGit => {
            rt.connect_machine(name)?;
            return relay(
                &rt,
                name,
                guest(&[
                    "GIT_NO_LAZY_FETCH=1",
                    "git",
                    "--no-replace-objects",
                    "--no-optional-locks",
                    "cat-file",
                    "--batch",
                ]),
                Duration::from_mins(1),
            );
        }
        // Stream the one-time publication transfer over the worker pipes.
        Operation::Sync | Operation::Restore | Operation::Export | Operation::Release => {
            rt.connect_machine(name)?;
            return relay(
                &rt,
                name,
                guest(&["python3", "-I", "-u", "/opt/lumi/project.py", action.into()]),
                if matches!(action, Operation::Export | Operation::Restore) {
                    // Allow a ten-minute draft build plus checkout and packaging.
                    Duration::from_mins(13)
                } else {
                    Duration::from_mins(3)
                },
            );
        }
        Operation::Services | Operation::Inspect | Operation::Logs => {
            // This read must never start a VM or delay its retirement indefinitely.
            rt.connect_machine(name)?;
            let mut request = String::new();
            io::stdin().take(512).read_to_string(&mut request)?;
            let (code, out, _) = rt.exec_with_options(
                name,
                if action == Operation::Services {
                    guest(&["python3", "-I", "/opt/lumi/serve.py", "services", &request])
                } else {
                    guest(&[
                        "/usr/bin/python3",
                        "-I",
                        "-c",
                        include_str!("../guest/observe.py"),
                        if action == Operation::Logs {
                            "logs"
                        } else {
                            "inspect"
                        },
                    ])
                },
                ExecOptions {
                    timeout: Some(Duration::from_secs(3)),
                    ..Default::default()
                },
            )?;
            ensure!(
                code == 0 && out.len() <= 65536,
                "Service status unavailable"
            );
            io::stdout().write_all(&out)?;
        }
        Operation::Serve | Operation::Status => {
            rt.connect_machine(name)?;
            let command = if action == Operation::Serve {
                "start"
            } else {
                "status"
            };
            io::stdout().write_all(&server(&rt, name, command)?)?;
        }
        Operation::Check => {
            rt.connect_machine(name)?;
            io::stderr().write_all(&exec(&rt, name, guest(&["node", "/opt/lumi/check.mjs"]))?)?;
            io::stdout().write_all(&branches::smoke_source(&rt, name)?)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

// Preserve the difference between a guest rejecting an operation and a
// worker failing to reach the VM, without passing guest stderr to the host.
const GUEST_REJECTED: u8 = 65;
const MISSING_SOURCE: u8 = 66;
const GUEST_TIMEOUT: u8 = 124;

fn relay(
    rt: &EmbeddedRuntime,
    name: &str,
    cmd: Vec<String>,
    timeout: Duration,
) -> Result<ExitCode> {
    let session = rt.exec_session_open(
        name,
        cmd,
        ExecSessionOptions {
            timeout: Some(timeout),
            ..Default::default()
        },
    )?;
    let sender = session.clone();
    std::thread::spawn(move || -> Result<()> {
        let mut input = io::stdin().lock();
        let mut buf = [0u8; 16384];
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                sender.close_stdin()?;
                return Ok(());
            }
            sender.write_stdin(buf[..n].to_vec())?;
        }
    });
    let mut out = io::stdout().lock();
    for event in session.events() {
        match event {
            ExecEvent::Stdout(bytes) => {
                out.write_all(&bytes)?;
                out.flush()?;
            }
            ExecEvent::Stderr(bytes) => io::stderr().write_all(&bytes)?,
            ExecEvent::Error(e) => bail!("guest transport failed: {e}"),
            ExecEvent::Exit(0) => return Ok(ExitCode::SUCCESS),
            ExecEvent::Exit(66) => return Ok(ExitCode::from(MISSING_SOURCE)),
            ExecEvent::Exit(124) => return Ok(ExitCode::from(GUEST_TIMEOUT)),
            ExecEvent::Exit(code) => {
                eprintln!("Guest command exited with {code}");
                return Ok(ExitCode::from(GUEST_REJECTED));
            }
        }
    }
    bail!("guest disconnected")
}

/// Run just one operation in a worker with no provider credentials. The boot
/// process stays attached to the service's cgroup when its worker exits.
pub fn call(
    root: &Path,
    id: MachineId,
    action: Operation,
    input: Option<Value>,
) -> Result<Vec<u8>> {
    run(worker(root, id, action), action, input)
}

/// Persist each deployment event as the guest emits it, even if installation
/// fails and the machine must be discarded without returning a receipt.
pub fn call_progress(
    root: &Path,
    id: MachineId,
    action: Operation,
    input: Value,
    on_event: impl FnMut(Value) -> Result<()>,
) -> Result<Vec<u8>> {
    ensure!(
        matches!(action, Operation::Export | Operation::Release) && input["deployment"] == true,
        "Expected a deployment request"
    );
    run_with(worker(root, id, action), action, Some(input), |out| {
        protocol::read_progress(BufReader::new(out), on_event)
    })
}

fn run(command: Command, action: Operation, input: Option<Value>) -> Result<Vec<u8>> {
    run_with(command, action, input, |out| {
        let mut bytes = Vec::new();
        out.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

fn run_with(
    mut command: Command,
    action: Operation,
    input: Option<Value>,
    read: impl FnOnce(&mut ChildStdout) -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .spawn()?;
    // A large Git bundle can fill a pipe. Drain stdout concurrently and
    // continue draining on a storage failure so the worker can finish.
    let writer = child.stdin.take().zip(input).map(|(stream, data)| {
        std::thread::Builder::new().spawn(move || serde_json::to_writer(stream, &data))
    });
    let mut output = child.stdout.take().context("VM output unavailable")?;
    let result = read(&mut output);
    if result.is_err() {
        let _ = io::copy(&mut output, &mut io::sink());
    }
    drop(output);
    let status = child.wait()?;
    let written = writer.transpose()?.map(|task| task.join());
    if !status.success() {
        let code = status.code();
        tracing::Span::current().record("exit_code", code.unwrap_or(-1));
        return Err(worker_error(action, code).into());
    }
    if let Some(written) = written {
        written.map_err(|_| anyhow::anyhow!("VM input failed"))??;
    }
    result
}

fn worker_error(action: Operation, code: Option<i32>) -> ProjectError {
    if action == Operation::InstallPackages
        && let Some(code) = code
    {
        return packages::error(code);
    }
    if code == Some(i32::from(MISSING_SOURCE)) {
        return ProjectError::Unavailable(
            "The saved code is missing. Recover the VM disk from a backup.",
        );
    }
    if code == Some(i32::from(GUEST_TIMEOUT))
        && matches!(
            action,
            Operation::Export | Operation::Release | Operation::Restore
        )
    {
        return ProjectError::Conflict(
            "The operation timed out. Check the app's setup and start commands.",
        );
    }
    match (action, code == Some(i32::from(GUEST_REJECTED))) {
        (Operation::Export, true) => ProjectError::Conflict(
            "Could not package this version. Check the build and artifacts in lumi.json and /data/lumi-build.log in the draft.",
        ),
        (Operation::Restore, true) => ProjectError::Conflict(
            "Could not restore this version. Check its dependencies, build and start command.",
        ),
        (Operation::Release, true) => ProjectError::Conflict(
            "Could not publish this version. Check dependencies, startup and service ports.",
        ),
        _ => ProjectError::Unavailable("The app runtime is unavailable. Please try again."),
    }
}

pub fn smoke() -> Result<()> {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .prefix("lv-")
        .tempdir()?;
    let root = prepare(tmp.path())?;
    let id = MachineId::ephemeral();
    let diagnostic = |action| {
        let mut command = worker(&root, id, action);
        command.stderr(Stdio::inherit());
        command
    };
    let run_smoke = |action| run(diagnostic(action), action, None);
    let result = (|| -> Result<()> {
        let _: BootReceipt = serde_json::from_slice(&run_smoke(Operation::Offline)?)?;
        let app = serde_json::from_slice(&run_smoke(Operation::Check)?)?;
        let mut agent = diagnostic(Operation::Agent)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let req = json!({"id":1,"jsonrpc":"2.0","method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}});
        writeln!(
            agent.stdin.take().context("Missing Pi input pipe")?,
            "{req}"
        )?;
        let out = agent.wait_with_output()?;
        let reply: Value = serde_json::from_slice(&out.stdout)?;
        ensure!(
            out.status.success()
                && reply["id"] == 1
                && reply["result"]["protocolVersion"] == 1
                && reply["result"]["agentInfo"]["name"] == "Pi"
                && reply["result"]["agentCapabilities"]["loadSession"] == true,
            "ACP initialization failed"
        );
        branches::smoke(&root, id, app)
    })();
    if let Err(err) = reap(&root).and_then(|_| run_smoke(Operation::Stop)) {
        let path = tmp.keep();
        bail!("Smoke cleanup failed at {}: {err}", path.display());
    }
    result?;
    println!(
        "SmolVM tooling, Chromium, Pi, ACP, checkpoints, forks, publication and release restart passed."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_guest_has_no_external_network_or_host_directories() {
        let spec = machine_spec("lumi-test");
        assert!(spec.resources.no_workspace);
        assert!(spec.mounts.is_empty());
        assert!(!spec.resources.network);
        assert!(spec.ports.is_empty());
        assert!(spec.credentials.is_none());
        assert!(!spec.to_record().unwrap().network);
    }

    #[test]
    fn drain_worker_after_an_event_callback_fails() -> Result<()> {
        let mut worker = Command::new("sh");
        worker.args([
            "-ec",
            r#"
            echo '{"stage":"install","status":"running"}'
            head -c 300000 /dev/zero
            cat >/dev/null
        "#,
        ]);
        let result = run_with(
            worker,
            Operation::Release,
            Some(json!({"bundle": "A".repeat(300_000)})),
            |out| protocol::read_progress(BufReader::new(out), |_| bail!("Storage unavailable")),
        );
        assert_eq!(result.unwrap_err().to_string(), "Storage unavailable");
        Ok(())
    }

    #[test]
    fn failed_deployment_returns_progress_before_worker_error() {
        let mut worker = Command::new("sh");
        worker.args([
            "-c",
            r#"echo '{"stage":"start","status":"failed"}'; exit 65"#,
        ]);
        let mut received = None;
        let result = run_with(worker, Operation::Release, None, |out| {
            protocol::read_progress(BufReader::new(out), |event| {
                received = Some(event);
                Ok(())
            })
        });
        assert_eq!(received.unwrap()["status"], "failed");
        assert!(matches!(
            result.unwrap_err().downcast_ref::<ProjectError>(),
            Some(ProjectError::Conflict(_))
        ));
    }

    #[test]
    fn warm_resume_requires_matching_launch_settings_modules_and_package_lock() {
        let guest = Path::new(env!("CARGO_MANIFEST_DIR")).join("guest");
        let current = |file: &str| match file {
            "guest-launch" => Some(guest_launch().into_bytes()),
            _ => fs::read(guest.join(file)).ok(),
        };
        assert!(resume_compatible(current));
        for stale in [
            "guest-launch",
            "package-lock.json",
            "network.py",
            "publication.py",
            "serve.py",
            "supervision.py",
        ] {
            let old = |file: &str| {
                if file == stale {
                    Some(vec![])
                } else {
                    current(file)
                }
            };
            assert!(!resume_compatible(old), "{stale}");
        }
    }

    #[test]
    fn missing_disks_and_missing_commits_require_recovery() {
        for op in [
            Operation::Boot,
            Operation::Offline,
            Operation::BootRelease,
            Operation::Sync,
            Operation::Restore,
            Operation::Release,
        ] {
            let failure = worker_error(op, Some(i32::from(MISSING_SOURCE)));
            assert!(matches!(failure, ProjectError::Unavailable(_)));
            assert!(failure.to_string().contains("backup"));
        }
    }

    #[test]
    fn only_guest_rejections_of_version_changes_are_conflicts() {
        let rejected = Some(i32::from(GUEST_REJECTED));
        for op in [Operation::Export, Operation::Release, Operation::Restore] {
            let timeout = worker_error(op, Some(i32::from(GUEST_TIMEOUT)));
            assert!(timeout.to_string().contains("timed out"));
            assert!(matches!(
                worker_error(op, rejected),
                ProjectError::Conflict(_)
            ));
            for interrupted in [None, Some(1)] {
                assert!(matches!(
                    worker_error(op, interrupted),
                    ProjectError::Unavailable(_)
                ));
            }
        }
        assert!(matches!(
            worker_error(Operation::Sync, rejected),
            ProjectError::Unavailable(_)
        ));
    }
}
