//! Build disposable disks with the same tools as a real guest. The runtime
//! reader itself never invokes a program or mounts the image.
use super::super::{Query, Reply, objects};
use super::*;
use std::{
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    process::Command,
};

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .current_dir(repo)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=Lumi", "-c", "user.email=lumi@localhost"])
        .args(args)
        .output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn disk(root: &Path) -> Result<PathBuf> {
    let image = root.join("overlay.raw");
    let out = Command::new("mkfs.ext4")
        .args(["-q", "-F", "-b", "4096", "-O", "^has_journal", "-d"])
        .arg(root.join("root"))
        .arg(&image)
        .arg("16M")
        .output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(image)
}

fn repack(repo: &Path, by_offset: bool) -> Result<()> {
    if by_offset {
        git(repo, &["gc", "--prune=now"])?;
    } else {
        git(
            repo,
            &[
                "-c",
                "repack.useDeltaBaseOffset=false",
                "repack",
                "-a",
                "-d",
                "-f",
            ],
        )?;
    }
    git(repo, &["prune-packed"])?;
    let index = fs::read_dir(repo.join(".git/objects/pack"))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .find(|p| p.extension().is_some_and(|s| s == "idx"))
        .context("Missing pack index")?;
    let report = git(repo, &["verify-pack", "-v", index.to_str().unwrap()])?;
    let offset_in_pack = String::from_utf8(report)?
        .lines()
        .find_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            match fields.as_slice() {
                [_, "blob", _, _, pos, _, _] => pos.parse::<usize>().ok(),
                _ => None,
            }
        })
        .context("Fixture did not produce a blob delta")?;
    // Check that both Git delta representations actually occurred.
    let first_byte = fs::read(index.with_extension("pack"))?[offset_in_pack];
    assert_eq!((first_byte >> 4) & 7, if by_offset { 6 } else { 7 });
    Ok(())
}

#[test]
fn reads_loose_and_deltified_git_from_a_read_only_image() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let repo = root.join("root/upper/opt/debian/workspace");
    fs::create_dir_all(repo.join("nested"))?;
    git(&repo, &["init", "-q", "--object-format=sha1"])?;
    // Give Git enough repeated material for delta compression. The indentation
    // avoids language-specific function names in Git's unified diff headers.
    let mut source = "  unchanged line\n".repeat(1024);
    fs::write(repo.join("run"), "echo ok\n")?;
    for revision in 1..=3 {
        if revision == 2 {
            fs::set_permissions(repo.join("run"), fs::Permissions::from_mode(0o755))?;
        }
        source.push_str(&format!("revision {revision}\n"));
        fs::write(repo.join("nested/page.txt"), &source)?;
        fs::write(repo.join("image.bin"), [0, 255, revision])?;
        git(&repo, &["add", "."])?;
        git(&repo, &["commit", "-qm", "Edit"])?;
    }
    let listing = String::from_utf8(git(&repo, &["rev-list", "--objects", "--all"])?)?;
    let mut objects = Vec::new();
    for line in listing.lines() {
        let id = line.split(' ').next().unwrap();
        let kind = String::from_utf8(git(&repo, &["cat-file", "-t", id])?)?;
        let kind = kind.trim().to_owned();
        let bytes = git(&repo, &["cat-file", &kind, id])?;
        objects.push((id, (kind, bytes)));
    }

    let old = String::from_utf8(git(&repo, &["rev-parse", "HEAD~2"])?)?
        .trim()
        .to_owned();
    let head = String::from_utf8(git(&repo, &["rev-parse", "HEAD"])?)?
        .trim()
        .to_owned();
    let expected = git(&repo, &["diff", "--no-renames", "--abbrev=7", &old, &head])?;
    for pack in [None, Some(true), Some(false)] {
        if let Some(offset) = pack {
            repack(&repo, offset)?;
        }
        let image = disk(root)?;
        let before = fs::metadata(&image)?.modified()?;
        let mut reader = Offline::open(&image)?;
        for (oid, expected) in &objects {
            assert_eq!(&reader.object(oid)?, expected);
        }
        let Reply::File(bytes) = objects::read(
            &image,
            &Query::File {
                path: "nested/page.txt".into(),
                commit: head.clone(),
            },
        )?
        else {
            bail!("Expected file")
        };
        assert_eq!(bytes.as_deref(), Some(source.as_bytes()));
        let Reply::Diff { files, diff } = objects::read(
            &image,
            &Query::Diff {
                before: Some(old.clone()),
                commit: head.clone(),
            },
        )?
        else {
            bail!("Expected diff")
        };
        assert_eq!(files, ["image.bin", "nested/page.txt", "run"]);
        assert_eq!(diff, String::from_utf8_lossy(&expected));
        assert!(reader.object("../../../etc/passwd").is_err());
        assert!(reader.object(&"A".repeat(40)).is_err());
        assert!(reader.object(&"0".repeat(40)).is_err());
        assert_eq!(fs::metadata(&image)?.modified()?, before);
    }
    Ok(())
}

#[test]
fn rejects_redirected_or_corrupt_object_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let objects = root.join("root").join(&OBJECTS[1..]);
    fs::create_dir_all(objects.join("ab"))?;
    let oid = format!("ab{}", "0".repeat(38));
    let path = objects.join("ab").join(&oid[2..]);
    let redirected = objects.join("redirected");
    let mut compressed =
        flate2::read::ZlibEncoder::new(&b"blob 3\0abc"[..], flate2::Compression::fast());
    std::io::copy(&mut compressed, &mut fs::File::create(&redirected)?)?;
    symlink("../redirected", &path)?;
    let mut reader = Offline::open(&disk(root)?)?;
    assert!(
        reader
            .object(&oid)
            .unwrap_err()
            .to_string()
            .contains("Expected Git file")
    );
    fs::remove_file(&path)?;
    fs::rename(&redirected, path)?;
    let mut reader = Offline::open(&disk(root)?)?;
    assert!(
        reader
            .object(&oid)
            .unwrap_err()
            .to_string()
            .contains("ID mismatch")
    );
    Ok(())
}

/// Both binaries must find the same SmolVM disk. A workspace lock alone
/// cannot rule out a detached VM that is still writing to that disk.
#[tokio::test]
async fn only_reads_an_idle_unlocked_disk_for_the_selected_draft() -> Result<()> {
    use crate::store::{Brief, Starter, Workspace};
    use sha2::{Digest, Sha256};

    let tmp = tempfile::tempdir()?;
    let site = Workspace::open(tmp.path())?;
    let id = site
        .create(Brief {
            title: "Offline preview".into(),
            description: String::new(),
            starter: Starter::Blank,
        })?
        .id;
    let name = format!("lumi-{id}");
    let hash = hex::encode(Sha256::digest(name.as_bytes()));
    let machines = site.root().join("machines");
    let dir = machines.join("c/smolvm/vms").join(&hash[..16]);
    let server = machines.join("d/smolvm/server");
    fs::create_dir_all(&dir)?;
    fs::create_dir_all(&server)?;
    let db = rusqlite::Connection::open(server.join("smolvm.db"))?;
    db.execute("CREATE TABLE vms(name TEXT, data TEXT)", [])?;
    db.execute(
        "INSERT INTO vms VALUES(?1, json_object('state','running'))",
        [&name],
    )?;
    fs::write(dir.join("name"), &name)?;
    let lock = fs::File::create(dir.join("vm.lock"))?;
    let repo = tmp.path().join("root/upper/opt/debian/workspace");
    fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q", "--object-format=sha1"])?;
    fs::write(repo.join("index.html"), "Saved")?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "Save"])?;
    let head = String::from_utf8(git(&repo, &["rev-parse", "HEAD"])?)?;
    git(&repo, &["gc", "--prune=now"])?;
    fs::rename(disk(tmp.path())?, dir.join("overlay.raw"))?;

    #[cfg(feature = "microvm")]
    let reader = crate::machines::Pool::new(site, Default::default());
    #[cfg(not(feature = "microvm"))]
    let reader = site;
    let read = || {
        reader.read_source(
            id,
            Query::File {
                commit: head.trim().into(),
                path: "index.html".into(),
            },
        )
    };
    // Establish the exclusive lock before the first read. A concurrent
    // subprocess can briefly inherit a shared descriptor across fork/exec.
    lock.try_lock()?;
    assert_eq!(read().await.unwrap_err().to_string(), "VM disk is busy");
    lock.unlock()?;
    assert_eq!(
        read().await.unwrap_err().to_string(),
        "VM is not stopped or suspended"
    );
    db.execute("UPDATE vms SET data=json_object('state','paused')", [])?;
    fs::write(dir.join("name"), "another-machine")?;
    assert_eq!(read().await.unwrap_err().to_string(), "Wrong machine");
    fs::write(dir.join("name"), &name)?;
    let Reply::File(Some(bytes)) = read().await? else {
        bail!("Missing static preview")
    };
    assert_eq!(bytes, b"Saved");
    Ok(())
}
