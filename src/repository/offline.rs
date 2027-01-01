//! Read Git objects directly from a sleeping VM's writable filesystem.
//!
//! The VM lock belongs to the caller and must cover the lifetime of this
//! reader. The host only opens the image. All other paths are resolved inside
//! ext4, without following Git configuration, alternates, hooks or symlinks.
use super::{MAX_OBJECT, verify_object};
use crate::prelude::*;
use ext4_view::{Ext4, Ext4Error};
use flate2::read::ZlibDecoder;
use gix_hash::{Kind, ObjectId};
use gix_pack::{cache, data, index};
use std::{fs, io::Read, path::Path};

#[cfg(test)]
mod tests;

// SmolVM stores changes under the OverlayFS upper directory. Lumi runs Pi
// inside the Debian chroot, where the same repository is /workspace/.git.
const OBJECTS: &str = "/upper/opt/debian/workspace/.git/objects";
const HASH: Kind = Kind::Sha1;
const MIB: usize = 1024 * 1024;
const MAX_PACK_BYTES: usize = 192 * MIB;
const MAX_DELTAS: usize = 128;

/// One read operation, with a shared budget for pack files and their indexes.
pub(super) struct Offline {
    fs: Ext4,
    packs: Option<Vec<Pack>>,
    remaining: usize,
}

impl Offline {
    pub(super) fn open(image: &Path) -> Result<Self> {
        ensure!(image.symlink_metadata()?.is_file(), "Invalid VM disk");
        let fs = Ext4::load(Box::new(fs::File::open(image)?))?;
        // Check the components in order so that symlink_metadata never has
        // to follow an intermediate symlink. The image is stable under lock.
        let mut prefix = String::new();
        for part in OBJECTS.split('/').skip(1) {
            prefix.push('/');
            prefix.push_str(part);
            ensure!(directory(&fs, &prefix)?, "Missing Git object directory");
        }
        Ok(Self {
            fs,
            packs: None,
            remaining: MAX_PACK_BYTES,
        })
    }

    /// Resolve only a full, canonical object ID. Verify the content even when
    /// the index and pack agree, since the guest controls both of them.
    pub(super) fn object(&mut self, oid: &str) -> Result<(String, Vec<u8>)> {
        let id = ObjectId::from_hex(oid.as_bytes())?;
        ensure!(id.kind() == HASH && id == oid, "Invalid Git object ID");
        let (kind, bytes) = match self.loose(oid)? {
            Some(object) => object,
            None => self.packed(&id)?,
        };
        verify_object(oid, &kind, &bytes)?;
        Ok((kind, bytes))
    }

    fn loose(&self, oid: &str) -> Result<Option<(String, Vec<u8>)>> {
        let dir = format!("{OBJECTS}/{}", &oid[..2]);
        if !directory(&self.fs, &dir)? {
            return Ok(None);
        }
        let path = format!("{dir}/{}", &oid[2..]);
        let Some(file) = regular_file(&self.fs, &path)? else {
            return Ok(None);
        };
        // Bound both compressed input and inflated output, including space
        // for the loose header and zlib overhead on incompressible data.
        ensure!(
            file.metadata().len() <= (MAX_OBJECT + MIB) as u64,
            "Oversized Git object"
        );
        let mut raw = Vec::new();
        ZlibDecoder::new(file)
            .take((MAX_OBJECT + 64) as u64)
            .read_to_end(&mut raw)?;
        // Restrict decoding to the bounded header. Re-encode it to reject
        // noncanonical sizes such as "03" even if the payload has three bytes.
        let split = raw
            .iter()
            .take(63)
            .position(|&b| b == 0)
            .context("Missing Git header")?;
        let header = &raw[..=split];
        let (kind, size, offset) = gix_object::decode::loose_header(header)?;
        ensure!(
            size == (raw.len() - offset) as u64
                && header == gix_object::encode::loose_header(kind, size).as_slice(),
            "Invalid Git object header"
        );
        raw.drain(..offset);
        Ok(Some((kind.to_string(), raw)))
    }

    fn packed(&mut self, id: &ObjectId) -> Result<(String, Vec<u8>)> {
        if self.packs.is_none() {
            self.packs = Some(Pack::indexes(&self.fs, &mut self.remaining)?);
        }
        for pack in self.packs.iter_mut().flatten() {
            if let Some(index) = pack.index.lookup(id) {
                return pack.decode(&self.fs, index, &mut self.remaining);
            }
        }
        bail!("Missing saved Git object")
    }
}

fn directory(fs: &Ext4, path: &str) -> Result<bool> {
    match fs.symlink_metadata(path) {
        Ok(meta) => {
            ensure!(meta.is_dir(), "Expected Git directory");
            Ok(true)
        }
        Err(Ext4Error::NotFound) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn regular_file(fs: &Ext4, path: &str) -> Result<Option<ext4_view::File>> {
    match fs.symlink_metadata(path) {
        Ok(meta) => ensure!(meta.file_type().is_regular_file(), "Expected Git file"),
        Err(Ext4Error::NotFound) => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    Ok(Some(fs.open(path)?))
}

struct Pack {
    name: String,
    index: index::File<Vec<u8>>,
    data: Option<data::File<Vec<u8>>>,
}

impl Pack {
    fn indexes(fs: &Ext4, remaining: &mut usize) -> Result<Vec<Self>> {
        let dir = format!("{OBJECTS}/pack");
        let mut packs = Vec::new();
        if !directory(fs, &dir)? {
            return Ok(packs);
        }
        for (n, entry) in fs.read_dir(&dir)?.enumerate() {
            ensure!(n < 4096, "Oversized Git pack directory");
            let entry = entry?;
            let Ok(filename) = entry.file_name().as_str() else {
                continue;
            };
            let Some(hash) = filename
                .strip_prefix("pack-")
                .and_then(|s| s.strip_suffix(".idx"))
            else {
                continue;
            };
            let id = ObjectId::from_hex(hash.as_bytes())?;
            ensure!(id.kind() == HASH && id == hash, "Invalid Git pack name");
            let name = format!("{dir}/pack-{id}");
            let path = format!("{name}.idx");
            let index =
                index::File::from_data(Self::read(fs, &path, remaining)?, path.into(), HASH)?;
            ensure!(index.pack_checksum() == id, "Git pack index mismatch");
            packs.push(Self {
                name,
                index,
                data: None,
            });
        }
        Ok(packs)
    }

    fn read(fs: &Ext4, path: &str, remaining: &mut usize) -> Result<Vec<u8>> {
        let mut file = regular_file(fs, path)?.context("Missing Git pack file")?;
        let size = usize::try_from(file.metadata().len())?;
        *remaining = remaining
            .checked_sub(size)
            .context("Git pack read budget exceeded")?;
        let mut bytes = vec![0; size];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    fn decode(
        &mut self,
        fs: &Ext4,
        index: u32,
        remaining: &mut usize,
    ) -> Result<(String, Vec<u8>)> {
        // Load the pack only once its index identifies a requested object.
        // gix reads our bytes in memory. The path just labels the pack.
        let pack = match &self.data {
            Some(pack) => pack,
            None => {
                let path = format!("{}.pack", self.name);
                let data =
                    data::File::from_data(Self::read(fs, &path, remaining)?, path.into(), HASH)?
                        .with_alloc_limit_bytes(Some(3 * MAX_OBJECT));
                ensure!(
                    data.checksum() == self.index.pack_checksum()
                        && data.num_objects() == self.index.num_objects(),
                    "Git pack and index disagree"
                );
                self.data.insert(data)
            }
        };
        let offset = self.index.pack_offset_at_index(index);
        let entry = pack.entry(offset)?;
        // Cap the work of resolving a chain in addition to gix's allocation
        // limit and cycle checks. Stored packs must be self-contained.
        let mut base = entry.clone();
        for _ in 0..MAX_DELTAS {
            use data::entry::Header;
            let offset = match base.header {
                Header::OfsDelta { base_distance } => base
                    .checked_base_pack_offset(base_distance)
                    .context("Invalid Git delta offset")?,
                Header::RefDelta { base_id } => self.index.pack_offset_at_index(
                    self.index
                        .lookup(base_id)
                        .context("Missing Git delta base")?,
                ),
                _ => break,
            };
            base = pack.entry(offset)?;
        }
        ensure!(!base.header.is_delta(), "Git delta chain is too deep");
        let mut bytes = Vec::new();
        let result = pack.decode_entry(
            entry,
            &mut bytes,
            &mut gix_zlib::Inflate::default(),
            &|id, _| {
                self.index
                    .lookup(id)
                    .map(|n| {
                        pack.entry(self.index.pack_offset_at_index(n))
                            .map(data::decode::entry::ResolvedBase::InPack)
                    })
                    .transpose()
            },
            &mut cache::Never,
        )?;
        Ok((result.kind.to_string(), bytes))
    }
}
