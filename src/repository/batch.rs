//! Git's binary-safe batch protocol over the existing VM worker pipes.
//! Only full object IDs cross this boundary, never user-provided paths.
use super::{MAX_OBJECT, Query, Reply, objects, verify_object};
use crate::prelude::*;
use crate::vm::{self, Operation};
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::Stdio,
};

pub(crate) fn running(machines: &Path, id: MachineId, query: &Query) -> Result<Reply> {
    let mut child = vm::worker(machines, id, Operation::ReadGit)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().context("Missing input pipe")?;
    let mut output = BufReader::new(child.stdout.take().context("Missing output pipe")?);
    let result = objects::read_with(query, |oid| {
        writeln!(input, "{oid}")?;
        read_object(&mut output, oid)
    });
    // Closing the pipes also unblocks a guest whose response we rejected.
    drop(input);
    drop(output);
    let status = child.wait()?;
    ensure!(status.success(), "Guest Git process failed");
    result
}

fn read_object(output: &mut impl BufRead, oid: &str) -> Result<(String, Vec<u8>)> {
    let mut header = String::new();
    output.take(96).read_line(&mut header)?;
    let mut fields = header.split_ascii_whitespace();
    ensure!(
        header.ends_with('\n') && fields.next() == Some(oid),
        "Invalid Git reply"
    );
    let kind = fields.next().context("Missing Git object kind")?;
    let size: usize = fields.next().context("Missing Git object size")?.parse()?;
    ensure!(
        size <= MAX_OBJECT && fields.next().is_none(),
        "Invalid Git object size"
    );
    let mut data = vec![0; size];
    output.read_exact(&mut data)?;
    let mut end = [0];
    output.read_exact(&mut end)?;
    ensure!(end[0] == b'\n', "Incomplete Git object");
    verify_object(oid, kind, &data)?;
    Ok((kind.to_owned(), data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_incomplete_mismatched_and_oversized_replies() {
        let id = "a".repeat(40);
        for message in [
            "missing\n",
            "blob 999999999\n",
            "blob 8\nfoo",
            "blob 3\nfoo\n",
        ] {
            let bytes = format!("{id} {message}");
            assert!(read_object(&mut bytes.as_bytes(), &id).is_err());
        }
    }
}
