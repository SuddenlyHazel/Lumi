//! A machine's address is its Iroh public key. The same text must round-trip
//! through DNS labels, the database, worker arguments and service declarations.
use crate::store::Workspace;
use anyhow::{Context, Result, ensure};
use data_encoding::Encoding;
use data_encoding_macro::new_encoding;
use iroh_base::{EndpointId, SecretKey};
use rusqlite::{
    ToSql,
    types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef},
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt, fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    str::FromStr,
};

// One canonical spelling, including the unused bits in the final character.
// Iroh's default hexadecimal representation exceeds the DNS label limit.
const BASE32: Encoding = new_encoding! {
    symbols: "abcdefghijklmnopqrstuvwxyz234567",
};

/// Stable across boots, restores and updates. Forks and first publications
/// each get an independent keypair. Session and request IDs are separate.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct MachineId(EndpointId);

impl MachineId {
    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        self.0.as_bytes()
    }

    pub(crate) fn vm_name(self) -> String {
        format!("lumi-{self}")
    }

    /// For fixtures that never need to reconnect to a persistent machine.
    #[cfg(any(test, feature = "microvm"))]
    pub(crate) fn ephemeral() -> Self {
        Self(SecretKey::generate().public())
    }
}

impl From<EndpointId> for MachineId {
    fn from(id: EndpointId) -> Self {
        Self(id)
    }
}

impl fmt::Display for MachineId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        BASE32.encode_write(self.as_bytes(), f)
    }
}

impl fmt::Debug for MachineId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for MachineId {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        ensure!(text.len() == 52, "Invalid machine ID length");
        let mut bytes = [0; 32];
        BASE32
            .decode_mut(text.as_bytes(), &mut bytes)
            .map_err(|_| anyhow::anyhow!("Invalid machine ID encoding"))?;
        Ok(Self(
            EndpointId::from_bytes(&bytes).context("Invalid machine public key")?,
        ))
    }
}

impl Serialize for MachineId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for MachineId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl ToSql for MachineId {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(self.to_string().into())
    }
}

impl FromSql for MachineId {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        value
            .as_str()?
            .parse()
            .map_err(|e: anyhow::Error| FromSqlError::Other(e.into()))
    }
}

impl Workspace {
    fn key_dir(&self) -> Result<PathBuf> {
        let dir = self.root().join("bus-keys");
        let info = fs::symlink_metadata(&dir)?;
        ensure!(
            info.is_dir() && info.permissions().mode() & 0o077 == 0,
            "Invalid or unprotected machine key directory."
        );
        Ok(dir)
    }

    /// Persist the host's key before exposing the machine ID. A crash may
    /// leave an unused key, but a committed ID must always have its key.
    pub(crate) fn new_machine_id(&self) -> Result<MachineId> {
        let key = SecretKey::generate();
        let id = MachineId(key.public());
        let dir = self.root().join("bus-keys");
        if !dir.try_exists()? {
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&dir)?;
            fs::File::open(self.root())?.sync_all()?;
        }
        let dir = self.key_dir()?;
        let mut file = tempfile::NamedTempFile::new_in(&dir)?;
        file.write_all(&key.to_bytes())?;
        file.as_file().sync_all()?;
        file.persist_noclobber(dir.join(format!("{id}.key")))?;
        fs::File::open(dir)?.sync_all()?;
        Ok(id)
    }

    /// Clean up an allocation that failed before its draft or publication
    /// became visible. An ambiguous commit must never cost a machine its key.
    pub(crate) fn discard_unregistered_key(&self, id: MachineId) -> Result<()> {
        let registered: bool = self.connect()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM network_machines WHERE vm=?1)",
            [id],
            |row| row.get(0),
        )?;
        ensure!(!registered, "Machine is still registered");
        fs::remove_file(self.key_dir()?.join(format!("{id}.key")))?;
        Ok(())
    }

    /// Reuse exactly the original key. Generating a replacement here would
    /// silently give an existing machine a different address.
    #[cfg(any(test, feature = "microvm"))]
    pub(crate) fn machine_key(&self, id: MachineId) -> Result<SecretKey> {
        use std::io::Read;
        let path = self.key_dir()?.join(format!("{id}.key"));
        let info = fs::symlink_metadata(&path).context("Missing machine key.")?;
        ensure!(
            info.is_file() && info.permissions().mode() & 0o077 == 0 && info.len() == 32,
            "Invalid or unprotected machine key."
        );
        let mut bytes = [0; 32];
        fs::File::open(path)?.read_exact(&mut bytes)?;
        let key = SecretKey::from_bytes(&bytes);
        ensure!(key.public() == id.0, "Machine key does not match its ID.");
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Brief, Starter};

    #[test]
    fn one_spelling_round_trips_through_iroh_json_and_sqlite() -> Result<()> {
        let key = SecretKey::generate();
        let id = MachineId::from(key.public());
        let text = id.to_string();
        assert_eq!(text.len(), 52);
        assert!(
            text.bytes()
                .all(|b| b.is_ascii_lowercase() || matches!(b, b'2'..=b'7'))
        );
        assert_eq!(text.parse::<EndpointId>()?, key.public());
        assert_eq!(text.parse::<MachineId>()?, id);
        assert_eq!(serde_json::to_value(id)?, text);
        assert_eq!(
            serde_json::from_value::<MachineId>(text.clone().into())?,
            id
        );
        let db = rusqlite::Connection::open_in_memory()?;
        let stored: (String, MachineId) =
            db.query_row("SELECT ?1, ?1", [id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        assert_eq!(stored, (text.clone(), id));
        // The final symbol encodes a single bit. Reject aliases with any
        // nonzero trailing bits, even when they decode to the same bytes.
        let mut alias = text.clone();
        alias.replace_range(51.., if text.ends_with('a') { "b" } else { "r" });
        for invalid in [
            key.public().to_string(),
            text.to_ascii_uppercase(),
            format!("{text}===="),
            text[..51].to_owned(),
            alias,
            "0".repeat(52),
            uuid::Uuid::new_v4().to_string(),
        ] {
            assert!(invalid.parse::<MachineId>().is_err());
            assert!(serde_json::from_value::<MachineId>(invalid.into()).is_err());
        }
        Ok(())
    }

    #[test]
    fn older_workspace_is_left_intact() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("lumi.sqlite3");
        let db = rusqlite::Connection::open(&path)?;
        db.execute_batch(
            "CREATE TABLE drafts(id TEXT PRIMARY KEY); INSERT INTO drafts VALUES ('old');",
        )?;
        assert!(Workspace::open(dir.path()).is_err());
        assert_eq!(
            db.query_row("SELECT id FROM drafts", [], |r| r.get::<_, String>(0))?,
            "old"
        );
        assert!(!db.table_exists(None, "publications")?);
        assert!(!dir.path().join("bus-keys").exists());
        Ok(())
    }

    #[test]
    fn rejected_creation_leaves_no_key_and_existing_keys_are_protected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let brief = Brief {
            title: "Test".into(),
            description: String::new(),
            starter: Starter::Blank,
        };
        let draft = site.create(brief.clone())?;
        assert!(site.discard_unregistered_key(draft.id).is_err());
        site.connect()?.execute_batch(
            "CREATE TRIGGER reject BEFORE INSERT ON drafts BEGIN SELECT RAISE(ABORT, 'test'); END;",
        )?;
        assert!(site.create(brief).is_err());
        assert_eq!(fs::read_dir(site.key_dir()?)?.count(), 1);
        assert_eq!(
            MachineId::from(site.machine_key(draft.id)?.public()),
            draft.id
        );
        Ok(())
    }

    #[test]
    fn failed_commit_leaves_neither_a_draft_nor_a_key() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        // A deferred constraint lets the draft INSERT succeed and rejects
        // only the commit, exercising the second failure path in create_for.
        site.connect()?.execute_batch(
            "CREATE TABLE broken(project TEXT REFERENCES drafts(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER fail_commit AFTER INSERT ON drafts BEGIN
                 INSERT INTO broken VALUES ('missing');
             END;",
        )?;
        let error = site
            .create(Brief {
                title: "Test".into(),
                description: String::new(),
                starter: Starter::Blank,
            })
            .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code),
            Some(rusqlite::ErrorCode::ConstraintViolation)
        );
        assert!(site.list()?.is_empty());
        assert_eq!(fs::read_dir(site.key_dir()?)?.count(), 0);
        Ok(())
    }

    #[test]
    fn keys_survive_restart_and_fail_closed_when_lost_or_replaced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let id = site
            .create(Brief {
                title: "Identity".into(),
                description: String::new(),
                starter: Starter::Blank,
            })?
            .id;
        assert!(!site.connect()?.table_exists(None, "bus_identities")?);
        let path = dir.path().join("bus-keys").join(format!("{id}.key"));
        let mode = fs::metadata(&path)?.permissions().mode();
        assert_eq!(id, MachineId::from(site.machine_key(id)?.public()));
        assert_eq!(mode & 0o777, 0o600);
        let site = Workspace::open(dir.path())?;
        assert_eq!(id, MachineId::from(site.machine_key(id)?.public()));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(site.machine_key(id).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        fs::write(&path, SecretKey::generate().to_bytes())?;
        assert!(site.machine_key(id).is_err());
        fs::remove_file(&path)?;
        assert!(site.machine_key(id).is_err());
        assert!(!path.exists());
        Ok(())
    }
}
