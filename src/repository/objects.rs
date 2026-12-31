//! Both live and offline reads walk immutable Git objects by ID. They never
//! consult the working tree or use a guest filename as a host path.
use super::{Query, Reply, offline::Offline};
use anyhow::{Context, Result, ensure};
use gix_hash::{Kind::Sha1, ObjectId};
use gix_object::{CommitRefIter, TreeRefIter, tree::EntryMode};
use std::{
    collections::BTreeMap,
    fmt::Write,
    path::Path,
    time::{Duration, Instant},
};

// A tree can reference the same subtree many times. Charge every expansion,
// even when all its objects are already cached by the disk reader.
const MAX_DEPTH: usize = 128;
const MAX_PATH: usize = 4096;
const MAX_PATCH: usize = 4 << 20;
const MAX_TEXT: usize = 2 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Entry {
    mode: EntryMode,
    id: ObjectId,
}

/// The old and new entries at a path. An absent side is an addition or deletion.
type Pair = [Option<Entry>; 2];
type Changes = BTreeMap<Vec<u8>, Pair>;

pub(super) fn read(image: &Path, query: &Query) -> Result<Reply> {
    let mut db = Offline::open(image)?;
    read_with(query, |oid| db.object(oid))
}

/// The live adapter uses `git cat-file` in the guest. The sleeping adapter
/// supplies the same object contents straight from the VM's disk.
pub(super) fn read_with(
    query: &Query,
    fetch: impl FnMut(&str) -> Result<(String, Vec<u8>)>,
) -> Result<Reply> {
    let mut reader = Reader {
        fetch,
        entries_left: 100_000,
        bytes_left: 128 << 20,
    };
    match query {
        Query::File { commit, path } => {
            let root = reader.root(commit)?;
            Ok(Reply::File(reader.file(root, path)?))
        }
        Query::Diff { before, commit } => {
            let old = before.as_deref().map(|id| reader.root(id)).transpose()?;
            let new = reader.root(commit)?;
            let mut changes = Changes::new();
            reader.changes([old, Some(new)], &[], 0, &mut changes)?;
            let mut diff = String::new();
            let mut files = Vec::with_capacity(changes.len());
            let mut path_bytes = 0;
            let mut truncated = false;
            let mut render_left = Duration::from_secs(2);
            for (name, pair) in changes {
                let path = String::from_utf8_lossy(&name).into_owned();
                path_bytes += path.len();
                ensure!(path_bytes <= MAX_PATCH, "Too many changed paths");
                if !truncated {
                    let patch = reader.patch(&path, pair, &mut render_left)?;
                    if render_left.is_zero() {
                        diff.push_str("Diff truncated. Rendering took too long.\n");
                        truncated = true;
                    } else if diff.len() + patch.len() <= MAX_PATCH {
                        diff.push_str(&patch);
                    } else {
                        diff.push_str("Diff truncated.\n");
                        truncated = true;
                    }
                }
                files.push(path);
            }
            Ok(Reply::Diff { files, diff })
        }
    }
}

struct Reader<F> {
    fetch: F,
    entries_left: usize,
    bytes_left: usize,
}

impl<F: FnMut(&str) -> Result<(String, Vec<u8>)>> Reader<F> {
    fn charge(&mut self, size: usize) -> Result<()> {
        self.bytes_left = self
            .bytes_left
            .checked_sub(size)
            .context("Git read too large")?;
        Ok(())
    }

    fn load(&mut self, id: ObjectId, expected: &str) -> Result<Vec<u8>> {
        let (kind, bytes) = (self.fetch)(&id.to_string())?;
        ensure!(kind == expected, "Unexpected Git object type");
        self.charge(bytes.len())?;
        Ok(bytes)
    }

    fn root(&mut self, commit: &str) -> Result<ObjectId> {
        let bytes = self.load(ObjectId::from_hex(commit.as_bytes())?, "commit")?;
        Ok(CommitRefIter::from_bytes(&bytes, Sha1).tree_id()?)
    }

    /// Join the directory listings by raw filename. Conversion to display text
    /// happens only after lookup, so a lossy filename can never select a blob.
    fn directory(&mut self, trees: [Option<ObjectId>; 2]) -> Result<Changes> {
        let mut entries = Changes::new();
        for (side, tree) in trees.into_iter().enumerate() {
            let Some(tree) = tree else { continue };
            let bytes = self.load(tree, "tree")?;
            for item in TreeRefIter::from_bytes(&bytes, Sha1) {
                let item = item?;
                let name: &[u8] = item.filename;
                ensure!(
                    !matches!(name, b"" | b"." | b"..")
                        && !name.contains(&b'/')
                        && !name.eq_ignore_ascii_case(b".git")
                        && name.len() <= MAX_PATH,
                    "Invalid Git tree path"
                );
                ensure!(self.entries_left > 0, "Too many Git tree entries");
                self.entries_left -= 1;
                let entry = &mut entries.entry(name.to_vec()).or_default()[side];
                ensure!(entry.is_none(), "Duplicate Git tree entry");
                *entry = Some(Entry {
                    mode: item.mode,
                    id: item.oid.to_owned(),
                });
            }
        }
        Ok(entries)
    }

    /// Preview regular files only. A tracked symlink is a blob containing a
    /// target name, never an instruction to follow that name on either system.
    fn file(&mut self, mut tree: ObjectId, path: &str) -> Result<Option<Vec<u8>>> {
        ensure!(path.len() <= MAX_PATH, "Git path too long");
        let mut parts = path.split('/').peekable();
        let mut depth = 0;
        while let Some(part) = parts.next() {
            ensure!(depth <= MAX_DEPTH, "Git path too deep");
            let entries = self.directory([None, Some(tree)])?;
            let Some(entry) = entries.get(part.as_bytes()).and_then(|p| p[1]) else {
                return Ok(None);
            };
            if parts.peek().is_none() && entry.mode.is_blob() {
                return self.load(entry.id, "blob").map(Some);
            }
            if !entry.mode.is_tree() {
                return Ok(None);
            }
            tree = entry.id;
            depth += 1;
        }
        Ok(None)
    }

    /// Descend only into changed directories. A file replacing a directory
    /// generates both a file addition and deletions for all former children.
    fn changes(
        &mut self,
        trees: [Option<ObjectId>; 2],
        prefix: &[u8],
        depth: usize,
        changes: &mut Changes,
    ) -> Result<()> {
        ensure!(depth <= MAX_DEPTH, "Git tree too deep");
        if trees[0] == trees[1] {
            return Ok(());
        }
        for (name, pair) in self.directory(trees)? {
            if pair[0] == pair[1] {
                continue;
            }
            ensure!(prefix.len() + name.len() <= MAX_PATH, "Git path too long");
            self.charge(prefix.len() + name.len())?;
            let mut path = [prefix, &name].concat();
            let children = pair.map(|e| e.filter(|e| e.mode.is_tree()).map(|e| e.id));
            if children != [None, None] {
                path.push(b'/');
                self.changes(children, &path, depth + 1, changes)?;
                path.pop();
            }
            let files = pair.map(|e| e.filter(|e| !e.mode.is_tree()));
            if files != [None, None] {
                changes.insert(path, files);
            }
        }
        Ok(())
    }

    fn content(&mut self, entry: Option<Entry>) -> Result<Vec<u8>> {
        match entry {
            None => Ok(Vec::new()),
            Some(e) if e.mode.is_commit() => {
                Ok(format!("Subproject commit {}\n", e.id).into_bytes())
            }
            Some(e) => self.load(e.id, "blob"),
        }
    }

    fn patch(
        &mut self,
        path: &str,
        [old, new]: Pair,
        render_left: &mut Duration,
    ) -> Result<String> {
        // Git represents a change of object type as deletion and addition.
        if let (Some(a), Some(b)) = (old, new)
            && (a.mode.is_link() != b.mode.is_link() || a.mode.is_commit() != b.mode.is_commit())
        {
            let mut deleted = self.patch(path, [old, None], render_left)?;
            if !render_left.is_zero() {
                deleted.push_str(&self.patch(path, [None, new], render_left)?);
            }
            return Ok(deleted);
        }
        let path = path.escape_debug().to_string();
        let mut patch = format!("diff --git a/{path} b/{path}\n");
        let mut suffix = String::new();
        match (old, new) {
            (None, Some(b)) => writeln!(patch, "new file mode {:o}", b.mode)?,
            (Some(a), None) => writeln!(patch, "deleted file mode {:o}", a.mode)?,
            (Some(a), Some(b)) if a.mode != b.mode => {
                writeln!(patch, "old mode {:o}\nnew mode {:o}", a.mode, b.mode)?;
                if a.id == b.id {
                    return Ok(patch);
                }
            }
            (Some(a), Some(_)) => suffix = format!(" {:o}", a.mode),
            (None, None) => return Ok(String::new()),
        }
        let [a, b] = [old, new].map(|entry| entry.map_or(ObjectId::null(Sha1), |e| e.id));
        writeln!(
            patch,
            "index {}..{}{suffix}",
            a.to_hex_with_len(7),
            b.to_hex_with_len(7)
        )?;
        let from = old.map_or_else(|| "/dev/null".to_owned(), |_| format!("a/{path}"));
        let to = new.map_or_else(|| "/dev/null".to_owned(), |_| format!("b/{path}"));
        let left = self.content(old)?;
        let right = self.content(new)?;
        // Fetching blobs through a live VM can take longer than reading its
        // disk directly. Only charge the shared budget for rendering them.
        let start = Instant::now();
        match (text(&left), text(&right)) {
            (Some(a), Some(b))
                if a.len() + b.len() > MAX_TEXT
                    || a.split(['\r', '\n']).chain(b.split(['\r', '\n'])).count() > 100_000 =>
            {
                patch.push_str("Text change too large to display.\n");
            }
            (Some(a), Some(b)) => {
                let edits = similar::TextDiff::configure()
                    .deadline(start + *render_left)
                    .diff_lines(a, b);
                write!(patch, "{}", edits.unified_diff().header(&from, &to))?;
            }
            _ => writeln!(patch, "Binary files {from} and {to} differ")?,
        }
        *render_left = render_left.saturating_sub(start.elapsed());
        Ok(patch)
    }
}

fn text(bytes: &[u8]) -> Option<&str> {
    if bytes.contains(&0) {
        None
    } else {
        std::str::from_utf8(bytes).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each object in these fixtures has a distinct single byte repeated to
    // form its ID. Hash verification is exercised by the disk reader tests.
    fn id(n: u8) -> String {
        format!("{n:02x}").repeat(20)
    }

    fn tree(entries: &[(&str, u8)]) -> Vec<u8> {
        let mut data = Vec::new();
        for (entry, target) in entries {
            data.extend_from_slice(entry.as_bytes());
            data.push(0);
            data.extend_from_slice(&[*target; 20]);
        }
        data
    }

    fn fixture(oid: &str) -> Result<(String, Vec<u8>)> {
        let (kind, data) = match u8::from_str_radix(&oid[..2], 16)? {
            n @ (1 | 2) => ("commit", format!("tree {}\n", id(n + 2)).into_bytes()),
            3 => (
                "tree",
                tree(&[("100644 app", 5), ("40000 lib", 6), ("100644 run", 7)]),
            ),
            4 => (
                "tree",
                tree(&[("40000 app", 8), ("40000 lib", 6), ("100755 run", 7)]),
            ),
            5 => ("blob", b"old\n".to_vec()),
            7 => ("blob", b"exec\n".to_vec()),
            8 => ("tree", tree(&[("100644 icon", 9), ("120000 link", 10)])),
            9 => ("blob", vec![0, 255, 1]),
            10 => ("blob", b"/etc/passwd".to_vec()),
            _ => anyhow::bail!("Unexpected object. Unchanged trees must stay unread."),
        };
        Ok((kind.into(), data))
    }

    #[test]
    fn file_reads_are_literal_and_never_follow_links() -> Result<()> {
        for name in [
            "app",
            "app/link",
            "app/link/file",
            "app/../run",
            ".git",
            "missing",
        ] {
            let query = Query::File {
                commit: id(2),
                path: name.into(),
            };
            assert!(matches!(read_with(&query, fixture)?, Reply::File(None)));
        }
        for (name, expected) in [("app/icon", &[0, 255, 1][..]), ("run", b"exec\n")] {
            let query = Query::File {
                commit: id(2),
                path: name.into(),
            };
            assert!(
                matches!(read_with(&query, fixture)?, Reply::File(Some(bytes)) if bytes == expected)
            );
        }
        Ok(())
    }

    #[test]
    fn diff_skips_shared_trees_and_tracks_type_and_mode_changes() -> Result<()> {
        let query = Query::Diff {
            before: Some(id(1)),
            commit: id(2),
        };
        let Reply::Diff { files, diff } = read_with(&query, fixture)? else {
            panic!()
        };
        assert_eq!(files, ["app", "app/icon", "app/link", "run"]);
        assert!(diff.contains("--- a/app\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n"));
        assert!(diff.contains("Binary files /dev/null and b/app/icon differ"));
        assert!(diff.contains("new file mode 120000"));
        assert!(diff.contains("+/etc/passwd\n\\ No newline at end of file"));
        assert!(diff.ends_with("old mode 100644\nnew mode 100755\n"));
        Ok(())
    }

    #[test]
    fn first_version_compares_against_the_empty_tree() -> Result<()> {
        let query = Query::Diff {
            before: None,
            commit: id(1),
        };
        let Reply::Diff { files, diff } = read_with(&query, |oid| {
            if oid == id(6) {
                Ok(("tree".into(), vec![]))
            } else {
                fixture(oid)
            }
        })?
        else {
            panic!()
        };
        assert_eq!(files, ["app", "run"]);
        assert!(diff.contains("--- /dev/null\n+++ b/app\n@@ -0,0 +1 @@\n+old\n"));
        Ok(())
    }

    #[test]
    fn large_text_is_identified_without_expanding_a_patch() -> Result<()> {
        let query = Query::Diff {
            before: None,
            commit: id(1),
        };
        for content in [vec![b'x'; MAX_TEXT + 1], vec![b'\r'; 100_001]] {
            let Reply::Diff { files, diff } = read_with(&query, |oid| {
                if oid == id(3) {
                    Ok(("tree".into(), tree(&[("100644 data", 5)])))
                } else if oid == id(5) {
                    Ok(("blob".into(), content.clone()))
                } else {
                    fixture(oid)
                }
            })?
            else {
                panic!()
            };
            assert_eq!(files, ["data"]);
            assert!(diff.contains("Text change too large to display."));
        }
        Ok(())
    }

    #[test]
    fn malformed_trees_and_runaway_recursion_are_rejected() {
        let query = Query::Diff {
            before: None,
            commit: id(1),
        };
        for entries in [
            vec![("100644 ../bad", 7)],
            vec![("100644 .git", 7)],
            vec![("100644 same", 7), ("100755 same", 5)],
            vec![("40000 loop", 3)],
        ] {
            let result = read_with(&query, |oid| {
                if oid == id(3) {
                    Ok(("tree".into(), tree(&entries)))
                } else {
                    fixture(oid)
                }
            });
            assert!(result.is_err());
        }
    }
}
