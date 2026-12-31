//! Resolve declared services without opening a machine's disk or waking it.
//!
//! An import always names a *draft* project. A published caller gets that
//! project's active publication, even when the draft has moved to a newer
//! version. The `network_machines` view selects the declarations belonging to
//! the accepted version in either case. A failed save or release never routes
//! traffic to the candidate configuration.

use crate::prelude::*;
use rmcp::schemars;
#[cfg(any(test, feature = "microvm"))]
use rusqlite::params;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ValueRef};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Protocol {
    Tcp,
    Udp,
}

impl Protocol {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

/// A guest listener. External clients need a binding on the VM network interface.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Export {
    pub protocol: Protocol,
    pub port: u16,
}

/// A binding on the calling guest. Only the receiver chooses the destination port.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Import {
    pub project: MachineId,
    pub service: String,
    pub protocol: Protocol,
    pub port: u16,
}

/// The service declarations selected from `lumi.json` in one Git commit.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub imports: BTreeMap<String, Import>,
    pub exports: BTreeMap<String, Export>,
}

impl FromSql for Config {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        serde_json::from_str(value.as_str()?).map_err(FromSqlError::other)
    }
}

/// Guest processes run unprivileged. The web server and bridge own
/// their ports on all interfaces, including the import addresses.
pub(crate) fn guest_port(port: u16) -> bool {
    port >= 1024 && !matches!(port, 8080 | 40587)
}

pub(crate) fn name(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

#[cfg(any(test, feature = "microvm"))]
impl Config {
    /// Validate the guest receipt before indexing it. The named provider
    /// may be published later, so resolve it when the caller sends traffic.
    pub(crate) fn parse(value: Value) -> Result<Self> {
        use sha2::{Digest, Sha256};
        use std::collections::HashSet;

        ensure!(value.is_object(), "Missing service declaration.");
        let config: Self = serde_json::from_value(value).context("Invalid service declaration.")?;
        ensure!(
            config.imports.len() <= 128 && config.exports.len() <= 128,
            "Use at most 128 imports and 128 exports."
        );
        let mut addresses = HashSet::new();
        for (alias, import) in &config.imports {
            ensure!(name(alias) && name(&import.service), "Invalid import name.");
            ensure!(guest_port(import.port), "Invalid import port.");
            // Match the guest's stable 127.x.y.z assignment. A collision
            // would let two aliases reach each other's local listeners.
            let hash = Sha256::digest(alias.as_bytes());
            ensure!(
                addresses.insert((hash[0].max(1), hash[1], hash[2])),
                "Two imports share a loopback address. Rename one alias."
            );
        }
        let mut listeners = HashSet::new();
        for (service, export) in &config.exports {
            ensure!(name(service), "Invalid export name.");
            ensure!(guest_port(export.port), "Invalid export port.");
            ensure!(
                listeners.insert((export.protocol, export.port)),
                "Two exports use the same listener."
            );
        }
        Ok(config)
    }
}

impl Workspace {
    /// List other machines' visible exports for Pi. The bound caller determines
    /// both owner and environment. The project returned here can be put directly
    /// in an import declaration.
    pub(crate) fn service_directory(&self, id: MachineId) -> Result<Value> {
        let db = self.connect()?;
        let mut query = db.prepare(
            "SELECT project, title, services FROM network_machines
             WHERE active AND vm<>?1 AND (owner, published) = (
                 SELECT owner, published FROM network_machines WHERE vm=?1 AND active)
             ORDER BY title, project",
        )?;
        let mut rows = query.query([id])?;
        let mut services = Vec::new();
        while let Some(row) = rows.next()? {
            let project: MachineId = row.get(0)?;
            let title: String = row.get(1)?;
            let config: Config = row.get(2)?;
            for (service, export) in config.exports {
                services.push(json!({
                    "project":project, "title":title, "service":service,
                    "protocol":export.protocol, "port":export.port,
                }));
            }
        }
        Ok(Value::Array(services))
    }

    /// Load the declarations for the selected machine's current attachment.
    #[cfg(any(test, feature = "microvm"))]
    pub(crate) fn service_config(&self, id: MachineId) -> Result<Config> {
        Ok(self.connect()?.query_row(
            "SELECT services FROM network_machines WHERE vm=?1 AND active",
            [id],
            |row| row.get(0),
        )?)
    }

    /// Resolve both sides in one SQLite snapshot. An untrusted guest supplies
    /// only a local alias and protocol. Its host attachment identifies the caller.
    #[cfg(any(test, feature = "microvm"))]
    pub(crate) fn resolve_service(
        &self,
        caller: MachineId,
        alias: &str,
        protocol: Protocol,
    ) -> Result<(MachineId, u16)> {
        let mut db = self.connect()?;
        let tx = db.transaction()?;
        let (owner, published, source): (String, bool, Config) = tx.query_row(
            "SELECT owner, published, services FROM network_machines WHERE vm=?1 AND active",
            [caller],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let import = source
            .imports
            .get(alias)
            .filter(|entry| entry.protocol == protocol)
            .context("Unknown service import.")?;

        let (id, target): (MachineId, Config) = tx.query_row(
            "SELECT vm, services FROM network_machines
             WHERE project=?1 AND owner=?2 AND published=?3 AND active AND vm<>?4",
            params![import.project, owner, published, caller],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let export = target
            .exports
            .get(&import.service)
            .filter(|entry| entry.protocol == protocol)
            .context("Service unavailable.")?;
        Ok((id, export.port))
    }

    /// Read the owner's declared connections for the studio. Include inactive
    /// publications so a missing service can be distinguished from an offline one.
    #[cfg(any(test, feature = "microvm"))]
    pub(crate) fn network_apps(&self, owner: &str) -> Result<Vec<Value>> {
        let db = self.connect()?;
        let mut query = db.prepare(
            "SELECT vm, project, title, published, active, services
             FROM network_machines WHERE owner=?1 ORDER BY published, title, vm",
        )?;
        let mut rows = query.query([owner])?;
        let mut apps = Vec::new();
        while let Some(row) = rows.next()? {
            let config: Config = row.get(5)?;
            apps.push(json!({
                "id":row.get::<_, MachineId>(0)?, "project":row.get::<_, MachineId>(1)?,
                "title":row.get::<_, String>(2)?, "published":row.get::<_, bool>(3)?,
                "active":row.get::<_, bool>(4)?, "imports":config.imports, "exports":config.exports,
            }));
        }
        Ok(apps)
    }
}

#[cfg(test)]
mod tests;
