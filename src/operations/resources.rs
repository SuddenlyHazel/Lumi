//! Linux host measurements. Keep disk accounting off the async runtime and
//! use allocated blocks, since guest images are sparse and checkpoints share files.
use crate::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Default, Serialize)]
struct Storage {
    disks: u64,
    suspended: u64,
    checkpoints: u64,
    runtime: u64,
    database: u64,
    logs: u64,
    other: u64,
    incomplete: bool,
    #[serde(skip)]
    by_vm: HashMap<MachineId, [u64; 3]>,
}

fn machine_dirs(root: &Path) -> HashMap<PathBuf, MachineId> {
    let mut dirs = HashMap::new();
    if let Ok(entries) = fs::read_dir(root.join("machines/c/smolvm/vms")) {
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            if let Ok(name) = fs::read_to_string(entry.path().join("name"))
                && let Some(id) = name
                    .trim()
                    .strip_prefix("lumi-")
                    .and_then(|s| s.parse().ok())
            {
                dirs.insert(entry.path(), id);
            }
        }
    }
    dirs
}

fn storage(root: &Path, dirs: &HashMap<PathBuf, MachineId>) -> Storage {
    let mut result = Storage::default();
    let mut seen = HashSet::new();
    let mut owners = HashMap::new();
    for (dir, id) in dirs {
        owners.insert(dir.clone(), (*id, false));
        owners.insert(
            dir.with_file_name(format!(
                ".{}.pause",
                dir.file_name().unwrap().to_string_lossy()
            )),
            (*id, true),
        );
    }
    let mut stack = vec![(root.to_owned(), None)];
    while let Some((path, owner)) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            result.incomplete = true;
            continue;
        };
        if meta.is_dir() {
            let owner = owners.get(&path).copied().or(owner);
            match fs::read_dir(path) {
                Ok(entries) => {
                    for entry in entries {
                        if let Ok(e) = entry {
                            stack.push((e.path(), owner));
                        } else {
                            result.incomplete = true;
                        }
                    }
                }
                Err(_) => result.incomplete = true,
            }
            continue;
        }
        if !meta.is_file() || (meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino()))) {
            continue;
        }
        let bytes = meta.blocks() * 512;
        let relative = path.strip_prefix(root).unwrap();
        let name = relative.to_string_lossy();
        let bucket = if name.starts_with("lumi.sqlite3") {
            &mut result.database
        } else if name.ends_with(".log") || name.ends_with(".jsonl") {
            &mut result.logs
        } else if name.starts_with("machines/checkpoints/") || (meta.nlink() > 1 && owner.is_some())
        {
            &mut result.checkpoints
        } else if let Some((id, paused)) = owner {
            let usage = result.by_vm.entry(id).or_default();
            if paused {
                usage[1] += bytes;
                &mut result.suspended
            } else {
                usage[0] += bytes;
                if name.ends_with(".raw") {
                    usage[2] += meta.len();
                }
                &mut result.disks
            }
        } else if relative.starts_with("machines") {
            &mut result.runtime
        } else {
            &mut result.other
        };
        *bucket += bytes;
    }
    result
}

#[derive(Default)]
struct Cpu {
    total: u64,
    idle: u64,
    cores: u64,
}
fn cpu() -> Result<Cpu> {
    let file = fs::read_to_string("/proc/stat")?;
    let mut lines = file.lines();
    let ticks = lines
        .next()
        .context("Missing CPU counters")?
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()?;
    ensure!(ticks.len() >= 5, "Incomplete CPU counters");
    Ok(Cpu {
        total: ticks.iter().sum(),
        idle: ticks[3] + ticks[4],
        cores: lines.take_while(|s| s.starts_with("cpu")).count() as u64,
    })
}

fn kib(file: &str, key: &str) -> Option<u64> {
    file.lines()
        .find_map(|s| s.strip_prefix(key))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

struct Process {
    start: u64,
    ticks: u64,
    rss: u64,
}
fn process(dir: &Path) -> Option<Process> {
    let (pid, expected) = smolvm::process::read_machine_pid_file(&dir.join("agent.pid"))?;
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<_> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let get = |i: usize| fields.get(i)?.parse::<u64>().ok();
    let start = get(19)?;
    if expected != Some(start) {
        return None;
    }
    Some(Process {
        start,
        ticks: get(11)? + get(12)?,
        rss: kib(&status, "VmRSS:")?,
    })
}

#[derive(Default)]
pub(super) struct Sampler {
    cpu: Option<Cpu>,
    previous: HashMap<MachineId, Process>,
    disk: Storage,
    scanned: i64,
}

impl Sampler {
    pub(super) fn sample(&mut self, root: &Path, at: i64, apps: &mut [Value]) -> Result<Value> {
        let dirs = machine_dirs(root);
        if at - self.scanned >= 60 || self.scanned == 0 {
            self.disk = storage(root, &dirs);
            self.scanned = at;
        }
        let next = cpu()?;
        let delta = self
            .cpu
            .as_ref()
            .map_or(0, |p| next.total.saturating_sub(p.total));
        let percent = |ticks: u64| (delta > 0).then(|| 100.0 * ticks as f64 / delta as f64);
        let busy = self
            .cpu
            .as_ref()
            .and_then(|p| percent(delta.saturating_sub(next.idle.saturating_sub(p.idle))));
        let memory = fs::read_to_string("/proc/meminfo")?;
        let total = kib(&memory, "MemTotal:").context("Missing host memory")?;
        let available = kib(&memory, "MemAvailable:").context("Missing available memory")?;
        let fs = rustix::fs::statvfs(root)?;
        let processes: HashMap<_, _> = dirs
            .into_iter()
            .filter_map(|(d, id)| Some((id, process(&d)?)))
            .collect();
        for app in apps {
            let id = serde_json::from_value::<MachineId>(app["id"].clone())?;
            let [bytes, suspended, logical] = self.disk.by_vm.get(&id).copied().unwrap_or_default();
            app["disk"] = json!(bytes);
            app["suspended"] = json!(suspended);
            app["logical"] = json!(logical);
            if let Some(p) = processes.get(&id) {
                app["rss"] = json!(p.rss);
                if let Some(old) = self.previous.get(&id).filter(|v| v.start == p.start) {
                    app["cpu"] = json!(
                        percent(p.ticks.saturating_sub(old.ticks)).map(|v| v * next.cores as f64)
                    );
                }
            }
        }
        self.previous = processes;
        let uptime = fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|line| line.split('.').next()?.parse::<u64>().ok());
        let kernel = fs::read_to_string("/proc/sys/kernel/osrelease").ok();
        let host = json!({"uptime":uptime,"kernel":kernel.as_deref().map(str::trim),"kvm":crate::vm::status(),"cpu":busy,"cores":next.cores,"memory":total.saturating_sub(available),"total":total,
            "disk":(fs.f_blocks-fs.f_bfree)*fs.f_frsize,"size":fs.f_blocks*fs.f_frsize,
            "free":fs.f_bavail*fs.f_frsize,"storage":self.disk,"scanned":self.scanned});
        self.cpu = Some(next);
        Ok(host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_counts_blocks_once_without_following_links() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let id = MachineId::ephemeral();
        let vm = root.join("machines/c/smolvm/vms/test");
        fs::create_dir_all(&vm)?;
        fs::write(vm.join("name"), id.vm_name())?;
        fs::File::create(vm.join("storage.raw"))?.set_len(1024 * 1024 * 1024)?;
        let checkpoint = root.join("machines/checkpoints");
        fs::create_dir(&checkpoint)?;
        let file = checkpoint.join("archive");
        fs::write(&file, [5; 8192])?;
        fs::hard_link(&file, checkpoint.join("copy"))?;
        std::os::unix::fs::symlink(root, vm.join("link"))?;
        let data = storage(root, &machine_dirs(root));
        assert_eq!(data.checkpoints, fs::metadata(file)?.blocks() * 512);
        assert_eq!(data.by_vm[&id][2], 1024 * 1024 * 1024);
        assert!(data.disks < 1024 * 1024);
        Ok(())
    }
}
