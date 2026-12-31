//! Automatic edit checkpoints keep one rolling history per project. An
//! explicit fork restores a checkpoint into an independent, cold-started VM.
use super::{Operation, exec, guest, secrets::Bindings};
use crate::prelude::*;
use smolvm::{
    checkpoint_store,
    embedded::EmbeddedRuntime,
    machine_spec::CreateSpec,
    portable_checkpoint::{self, CaptureOptions, capture_to_path_with_history},
};
use std::{
    fs,
    io::{self, Read},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

const RETAIN: usize = 5;
const STORE: &str = "checkpoints/store";

const FORK_SOURCE: &str = "lumi.fork.source";

#[derive(Deserialize)]
struct Checkpoint {
    commit: Option<String>,
}

#[derive(Deserialize)]
struct Fork {
    branch: MachineId,
}

#[derive(Deserialize)]
struct Discard {
    source: MachineId,
}

fn valid_commit(commit: &str) -> bool {
    commit == "new" || (commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()))
}

// Only collect Lumi's own numbered directories. Ordering by sequence keeps
// retention independent of clock corrections and repeated edits of one commit.
fn retained(directory: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_dir()
            && let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".checkpoint"))
            && let Some((number, commit)) = stem.split_once('-')
            && number.len() == 20
            && let Ok(number) = number.parse::<u64>()
            && valid_commit(commit)
        {
            paths.push((number, entry.path()));
        }
    }
    paths.sort_unstable();
    Ok(paths)
}

fn capture(id: MachineId, source: &str, commit: &str) -> Result<Value> {
    ensure!(valid_commit(commit), "Invalid checkpoint commit");
    let directory = Path::new("checkpoints").join(id.to_string());
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    let previous = retained(&directory)?;
    let sequence = previous
        .last()
        .map_or(0, |(n, _)| *n)
        .checked_add(1)
        .context("Checkpoint sequence exhausted")?;
    let checkpoint = format!("{sequence:020}-{commit}.checkpoint");
    let store = Path::new(STORE);
    let options = CaptureOptions {
        store_dir: Some(store.to_owned()),
        ..Default::default()
    };
    // Do not embed 32 ancestors inside each artifact. These directories
    // already retain independent, hard-linked views of the shared objects.
    let result = capture_to_path_with_history(source, &directory.join(&checkpoint), &options, 0)?;
    // SmolVM has durably published this checkpoint and resumed the source.
    // Never remove a prior generation to make room for a failed capture.
    if previous.len() >= RETAIN {
        let expired = previous.len() + 1 - RETAIN;
        for (_, path) in previous.into_iter().take(expired) {
            let generations = checkpoint_store::lineage_of(&path)?;
            let generation = generations.first().context("Missing checkpoint lineage")?;
            ensure!(generation.machine == source, "Checkpoint owner mismatch");
            fs::remove_dir_all(path)?;
            checkpoint_store::remove_lineage(store, &generation.id)?;
        }
        checkpoint_store::prune(store)?;
    }
    Ok(json!({
        "checkpoint": checkpoint,
        "sizeBytes": result.size_bytes,
        "reusedBytes": result.reused_bytes,
        "pauseMs": result.source_pause.as_millis(),
        "elapsedMs": result.elapsed.as_millis(),
    }))
}

pub(super) fn checkpoint(id: MachineId, source: &str) -> Result<Value> {
    let request: Checkpoint = serde_json::from_reader(io::stdin().take(4096))?;
    capture(id, source, request.commit.as_deref().unwrap_or("new"))
}

fn offline_restore() -> CreateSpec {
    // A restored checkpoint may not choose which addresses this host trusts.
    CreateSpec {
        allowed_cidrs: Some(vec![]),
        block_private: Some(vec![]),
        ..Default::default()
    }
}

fn head(rt: &EmbeddedRuntime, name: &str) -> Result<String> {
    let bytes = exec(rt, name, guest(&["git", "rev-parse", "HEAD"]))?;
    let hash = std::str::from_utf8(&bytes)?.trim();
    ensure!(
        hash.len() == 40 && valid_commit(hash),
        "Missing project commit"
    );
    Ok(hash.to_owned())
}

pub(super) fn fork(rt: &EmbeddedRuntime, id: MachineId, source: &str) -> Result<Value> {
    let request: Fork = serde_json::from_reader(io::stdin().take(4096))?;
    let child = request.branch.vm_name();
    ensure!(
        rt.machine_record(&child)?.is_none(),
        "Project already exists"
    );
    rt.connect_machine(source)?;
    let commit = head(rt, source)?;
    // We take only the disk state. Flush guest writes to that disk before
    // taking its snapshot, including records saved outside the Git tree.
    // SmolVM's sync_machine only covers staged host mounts.
    exec(rt, source, guest(&["/usr/bin/sync"]))?;
    let mut stats = capture(id, source, &commit)?;
    let checkpoint = Path::new("checkpoints")
        .join(id.to_string())
        .join(stats["checkpoint"].as_str().context("Missing checkpoint")?);
    let mut spec = offline_restore();
    spec.labels.insert(FORK_SOURCE.into(), id.to_string());
    spec.detached = true;
    // Restoring into a new root gives both projects independent lifetimes.
    // A running SmolVM child would prevent its parent stopping or sleeping.
    rt.restore_checkpoint_machine_with_spec(&child, &checkpoint, Default::default(), &spec)?;
    let prepare = || -> Result<()> {
        // Discard saved RAM before the first launch. Never replay the
        // parent's server, background jobs or open network connections.
        let dir = smolvm::agent::vm_data_dir(&child);
        portable_checkpoint::consume(&dir)?;
        ensure!(portable_checkpoint::pending_dir(&dir).is_none());
        // This offline boot clears inherited credential bindings and the
        // copied Pi session before the app can be opened in the studio.
        Bindings::default().start(rt, &child, false)?;
        super::install(rt, &child)?;
        exec(
            rt,
            &child,
            guest(&[
                "sh",
                "-c",
                r#"d="$HOME/.lumi-agent"; if [ -e "$d" ] || [ -L "$d" ]; then rm -r -- "$d"; fi"#,
            ]),
        )?;
        ensure!(
            head(rt, &child)? == commit,
            "Forked source differs from project"
        );
        exec(rt, &child, guest(&["/usr/bin/sync"]))?;
        rt.stop_machine(&child)?;
        Ok(())
    };
    if let Err(error) = prepare() {
        rt.delete_machine(&child)?;
        return Err(error);
    }
    stats["commit"] = json!(commit);
    Ok(stats)
}

// The caller holds the source's edit lock and only invokes this if saving
// the new project failed. Never accept an arbitrary VM as a cleanup target.
pub(super) fn discard_fork(rt: &EmbeddedRuntime, name: &str) -> Result<()> {
    let request: Discard = serde_json::from_reader(io::stdin().take(4096))?;
    if let Some(record) = rt.machine_record(name)? {
        ensure!(
            record.labels.get(FORK_SOURCE) == Some(&request.source.to_string())
                && name != request.source.vm_name(),
            "Wrong fork source"
        );
        rt.delete_machine(name)?;
    }
    Ok(())
}

/// Prune checkpoint objects left behind by interrupted operations.
pub(crate) fn reap(machines: &Path) -> Result<()> {
    let store = machines.join(STORE);
    if store.join("objects").is_dir() {
        checkpoint_store::prune(&store)?;
    }
    Ok(())
}

/// Exercise restore without starting, replacing or rewinding the live app.
/// Inspect the restored worktree before a normal boot can change it.
pub(super) fn check_recovery(rt: &EmbeddedRuntime, id: MachineId) -> Result<()> {
    let directory = Path::new("checkpoints").join(id.to_string());
    let checkpoints = retained(&directory)?;
    ensure!(
        checkpoints.len() == RETAIN && checkpoints[0].0 == 2,
        "Wrong checkpoint retention"
    );
    ensure!(
        checkpoint_store::list_lineage(Path::new(STORE))?.len() == RETAIN,
        "Expired checkpoint still in the store"
    );
    let artifact = &checkpoints[0].1;
    let lineage = checkpoint_store::lineage_of(artifact)?;
    ensure!(lineage.len() == 1, "Unexpected embedded history");
    let name = format!("smoke-{}", MachineId::ephemeral());
    rt.restore_checkpoint_machine_detached_with_spec(&name, artifact, &offline_restore())?;
    let check = (|| -> Result<()> {
        rt.connect_machine(&name)?;
        let head = super::exec(rt, &name, super::guest(&["git", "rev-parse", "HEAD"]))?;
        let head = std::str::from_utf8(&head)?.trim();
        ensure!(valid_commit(head) && artifact.ends_with(format!("{:020}-{head}.checkpoint", 2)));
        let page = super::exec(rt, &name, super::guest(&["cat", "index.html"]))?;
        ensure!(page == b"original", "Restored checkpoint content changed");
        Ok(())
    })();
    rt.delete_machine(&name)?;
    check
}

/// Seed the temporary smoke VM with two real Git versions. The first
/// version will be restored in the fork to verify its own data and packages.
pub(super) fn smoke_source(rt: &EmbeddedRuntime, name: &str) -> Result<Vec<u8>> {
    exec(
        rt,
        name,
        guest(&[
            "python3",
            "-I",
            "-c",
            r#"
import json, sys
from pathlib import Path
sys.path.insert(0, "/opt/lumi")
import project
def save(text, start):
    Path("index.html").write_text(text)
    Path("lumi.json").write_text(json.dumps({"start": "set -e\n" + start + "\nexec python3 -m http.server 8080"}))
    return project.commit(text)
with project.workspace():
    project.initialize({"commit": None, "create": True})
    target = save("changed in the copy", """
test ! -e "$HOME/.lumi-agent/session.jsonl"
test "$(cat /data/record)" = record
test "$(cat node_modules/proof)" = package
echo changed > /data/record""")
    head = save("original", """
mkdir -p "$HOME/.lumi-agent" node_modules
echo session > "$HOME/.lumi-agent/session.jsonl"
echo record > /data/record
echo package > node_modules/proof""")
    print(json.dumps({"commit":head, "targetCommit":target}))
"#,
        ]),
    )
}

fn smoke_command(
    root: &Path,
    id: MachineId,
    op: Operation,
    input: Option<Value>,
) -> Result<Vec<u8>> {
    let mut worker = super::worker(root, id, op);
    worker.stderr(std::process::Stdio::inherit());
    super::run(worker, op, input)
}

pub(super) fn smoke(root: &Path, id: MachineId, app: Value) -> Result<()> {
    let run_on = |machine, action, input| smoke_command(root, machine, action, input);
    run_on(id, Operation::Sync, Some(json!({"commit":app["commit"]})))?;
    run_on(id, Operation::Serve, None)?;
    for n in 1..=RETAIN {
        let request = json!({"commit":app["commit"]});
        let stats: Value =
            serde_json::from_slice(&run_on(id, Operation::Checkpoint, Some(request))?)?;
        println!("Checkpoint {n}: {stats}");
        ensure!(
            n == 1 || stats["reusedBytes"].as_u64().is_some_and(|n| n > 0),
            "No incremental checkpoint reuse"
        );
        run_on(id, Operation::Status, None)?;
    }
    let copy = MachineId::ephemeral();
    let stats: Value =
        serde_json::from_slice(&run_on(id, Operation::Fork, Some(json!({"branch":copy})))?)?;
    ensure!(stats["commit"] == app["commit"]);
    run_on(id, Operation::Status, None)?;
    reap(root)?;
    let export = run_on(id, Operation::Export, Some(json!({"commit":app["commit"]})))?;
    run_on(id, Operation::Stop, None)?;
    run_on(copy, Operation::Offline, None)?;
    let changed: Value =
        serde_json::from_slice(&run_on(copy, Operation::Restore, Some(app.clone()))?)?;
    ensure!(changed["baseCommit"] == app["commit"] && changed["commit"] != app["commit"]);
    let bytes = crate::repository::running(
        root,
        copy,
        &crate::repository::Query::File {
            path: "index.html".into(),
            commit: changed["commit"]
                .as_str()
                .context("Missing restored commit")?
                .into(),
        },
    )?;
    ensure!(
        matches!(bytes, crate::repository::Reply::File(Some(bytes)) if bytes == b"changed in the copy")
    );
    run_on(copy, Operation::Status, None)?;
    run_on(copy, Operation::Stop, None)?;
    ensure!(
        super::call(
            root,
            id,
            Operation::DiscardFork,
            Some(json!({"source":copy}))
        )
        .is_err()
    );
    run_on(copy, Operation::DiscardFork, Some(json!({"source":id})))?;
    run_on(id, Operation::CheckRecovery, None)?;
    smoke_release(root, serde_json::from_slice(&export)?)
}

/// Exercise bundle import with the Git shipped in the VM. The host Git
/// used by the Python tests can accept different command-line arguments.
fn smoke_release(root: &Path, mut transfer: Value) -> Result<()> {
    let release = MachineId::ephemeral();
    let run = |op, input| smoke_command(root, release, op, input);
    transfer["previous"] = Value::Null;
    let saved = json!({"commit":transfer["commit"]});
    for (create, input) in [(true, transfer), (false, saved.clone())] {
        let start = || -> Result<()> {
            let boot = json!({"network":false,"create":create});
            run(Operation::BootRelease, Some(boot))?;
            let receipt = run(Operation::Release, Some(input))?;
            ensure!(serde_json::from_slice::<Value>(&receipt)? == saved);
            run(Operation::Status, None)?;
            Ok(())
        };
        let result = start();
        run(Operation::Stop, None)?;
        result?;
    }
    run(Operation::DiscardRelease, None)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_only_considers_numbered_project_checkpoints() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let commit = "a".repeat(40);
        for name in [
            format!("{:020}-{commit}.checkpoint", 10),
            format!("{:020}-new.checkpoint", 2),
            format!("{:020}-short.checkpoint", 6),
            format!("{:020}-{commit}.backup", 9),
            "notes.checkpoint".into(),
        ] {
            fs::create_dir(dir.join(name))?;
        }
        std::os::unix::fs::symlink(dir, dir.join(format!("{:020}-new.checkpoint", 4)))?;
        let ids: Vec<_> = retained(dir)?.into_iter().map(|(n, _)| n).collect();
        assert_eq!(ids, [2, 10]);
        assert!(!valid_commit("../another-checkpoint"));
        Ok(())
    }
}
