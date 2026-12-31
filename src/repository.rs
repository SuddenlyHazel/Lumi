//! Read only the objects reachable from an accepted source version.
//!
//! A running VM supplies objects through one Git batch process. When the VM
//! is asleep we read the same objects from its disk without starting the VM.
//! Both paths use the same tree traversal, file policy and diff renderer.
use crate::prelude::*;
use std::{fs, path::Path};

#[cfg(feature = "microvm")]
mod batch;
mod objects;
mod offline;

// A query can load a whole pack and its index. Bound aggregate memory even
// when a static preview requests dozens of assets at the same time.
pub(crate) static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
const MAX_OBJECT: usize = 32 << 20;

/// Neither the guest process nor its disk is trusted to return the object
/// named by the parent tree. Check the canonical Git header and payload.
fn verify_object(oid: &str, kind: &str, bytes: &[u8]) -> Result<()> {
    ensure!(
        matches!(kind, "commit" | "tree" | "blob"),
        "Invalid Git object type"
    );
    ensure!(bytes.len() <= MAX_OBJECT, "Git object is too large");
    let mut digest = gix_hash::hasher(gix_hash::Kind::Sha1);
    digest.update(format!("{kind} {}\0", bytes.len()).as_bytes());
    digest.update(bytes);
    ensure!(digest.try_finalize()? == oid, "Git object ID mismatch");
    Ok(())
}

pub(crate) enum Query {
    File {
        commit: String,
        path: String,
    },
    Diff {
        before: Option<String>,
        commit: String,
    },
}

#[derive(Debug)]
pub(crate) enum Reply {
    File(Option<Vec<u8>>),
    Diff { files: Vec<String>, diff: String },
}

#[cfg(feature = "microvm")]
pub(crate) use batch::running;

#[cfg(feature = "microvm")]
pub(crate) type Reader = crate::machines::Pool;

#[cfg(not(feature = "microvm"))]
pub(crate) type Reader = crate::store::Workspace;

#[cfg(not(feature = "microvm"))]
impl Reader {
    // The studio-only build holds the same exclusive workspace lock as the
    // VM build. It never starts a guest, including for a static preview.
    pub(crate) async fn read_source(&self, id: MachineId, query: Query) -> Result<Reply> {
        let machines = self.root().join("machines");
        let permit = READERS.acquire().await?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            sleeping(&machines, id, &query)
        })
        .await?
    }
}

/// SmolVM places writable disks under XDG_CACHE_HOME and records VM state
/// under SMOLVM_DATA_DIR. See the worker environment in vm.rs. This is the
/// only code outside SmolVM that needs to know its on-disk layout.
pub(crate) fn sleeping(machines: &Path, id: MachineId, query: &Query) -> Result<Reply> {
    let name = id.vm_name();
    let dir = machines.join("c/smolvm/vms").join(directory_name(&name));
    ensure!(dir.symlink_metadata()?.is_dir(), "Missing VM directory");
    let lock = fs::File::open(dir.join("vm.lock"))?;
    lock.try_lock_shared().context("VM disk is busy")?;
    ensure!(
        fs::read_to_string(dir.join("name"))?.trim() == name,
        "Wrong machine"
    );

    // A detached VMM can outlive the launcher that held vm.lock. Refuse
    // uncertain states, even if Lumi has yet to register a running VM.
    let db = rusqlite::Connection::open_with_flags(
        machines.join("d/smolvm/server/smolvm.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let idle: bool = db.query_row(
        "SELECT (data ->> 'state') IN ('paused','stopped') FROM vms WHERE name=?1",
        [&name],
        |row| row.get(0),
    )?;
    ensure!(idle, "VM is not stopped or suspended");
    objects::read(&dir.join(OVERLAY), query)
}

const OVERLAY: &str = "overlay.raw";

/// Check before asking SmolVM to start a saved VM. Otherwise the runtime
/// can allocate a blank disk in place of a missing one.
#[cfg(feature = "microvm")]
pub(crate) fn has_disk(name: &str) -> bool {
    smolvm::agent::vm_data_dir(name)
        .join(OVERLAY)
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_file())
}

#[cfg(feature = "microvm")]
fn directory_name(name: &str) -> String {
    smolvm::agent::vm_dir_hash(name)
}

// Mirror the pinned runtime's directory key without linking the VMM into
// the studio-only build. The name file above must independently match.
#[cfg(not(feature = "microvm"))]
fn directory_name(name: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(name.as_bytes())[..8])
}
