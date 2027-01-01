//! The operator chooses the host address for each request or sets one for
//! automatic approval. An approval follows the exact named export.
use crate::{
    prelude::*,
    services::{self, Protocol},
};
use rmcp::schemars;
#[cfg(feature = "microvm")]
use rusqlite::OptionalExtension;
use rusqlite::{
    Connection, params,
    types::{FromSql, FromSqlError, FromSqlResult, ValueRef},
};
use serde::de::{
    DeserializeOwned,
    value::{Error as DecodeError, StrDeserializer},
};
use std::net::SocketAddrV4;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PortRequest {
    /// Name of the export in lumi.json.
    pub service: String,
    pub protocol: Protocol,
    /// Guest port of that export. The operator chooses the external address and port.
    pub port: u16,
    /// Explain who needs to connect and why. Do not include credentials.
    pub reason: String,
}

impl PortRequest {
    pub(crate) fn validate(&mut self) -> Result<(), &'static str> {
        if !services::name(&self.service) {
            return Err("Use the lowercase service name from lumi.json.");
        }
        if !services::guest_port(self.port) {
            return Err("Use a guest port from 1024 to 65535, excluding 8080 and 40587.");
        }
        self.reason = self.reason.trim().to_owned();
        if self.reason.is_empty()
            || self.reason.chars().count() > 500
            || self.reason.chars().any(char::is_control)
        {
            return Err("Give a one-line reason of up to 500 characters.");
        }
        Ok(())
    }

    pub(crate) fn same_export(&self, other: &Self) -> bool {
        self.service == other.service && self.protocol == other.protocol && self.port == other.port
    }

    pub(crate) fn matches(&self, config: &services::Config) -> bool {
        config
            .exports
            .get(&self.service)
            .is_some_and(|e| e.protocol == self.protocol && e.port == self.port)
    }

    /// Both Pi and stdio use the same uniqueness constraint. Retrying a tool
    /// call must never replace an operator's decision or its original reason.
    pub(crate) fn insert(&self, db: &Connection, project: MachineId) -> Result<()> {
        let inserted = db.execute(
            "INSERT INTO port_requests(project,service,protocol,port,reason)
             VALUES(?1,?2,?3,?4,?5)
             ON CONFLICT(project,service,protocol,port) DO NOTHING",
            params![
                project,
                self.service,
                self.protocol.as_str(),
                self.port,
                self.reason
            ],
        )?;
        // Participate in the caller's save transaction. A retry, even after
        // a change of policy, must never requeue a previous decision.
        if inserted == 1 {
            db.execute(
                "INSERT INTO port_auto(request, outcome)
                 SELECT ?1, 'queued' FROM port_policy WHERE address IS NOT NULL",
                [db.last_insert_rowid()],
            )?;
        }
        Ok(())
    }
}

/// Outcome of the host's one automatic attempt. A blocked request stays
/// pending until an operator decides it. A manual decision clears this field.
#[derive(Clone, Copy, Deserialize, Serialize, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Automatic {
    Queued,
    Accepted,
    Blocked,
}

#[derive(Clone, Copy, Deserialize, Serialize, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Status {
    Pending,
    Approved,
    Denied,
    Revoked,
}

// The request columns store the same lowercase labels as the tool protocol.
// Decode from the borrowed SQLite text without allocating a JSON string.
fn read_label<T: DeserializeOwned>(value: ValueRef<'_>) -> FromSqlResult<T> {
    T::deserialize(StrDeserializer::<DecodeError>::new(value.as_str()?))
        .map_err(FromSqlError::other)
}

impl FromSql for Protocol {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        read_label(value)
    }
}

impl FromSql for Status {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        read_label(value)
    }
}

impl FromSql for Automatic {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        read_label(value)
    }
}

#[cfg(feature = "microvm")]
impl Status {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Revoked => "revoked",
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Record {
    pub id: i64,
    pub project: MachineId,
    pub title: String,
    pub owner: String,
    #[serde(flatten)]
    pub request: PortRequest,
    pub status: Status,
    pub automatic: Option<Automatic>,
    pub listen: Option<SocketAddrV4>,
    pub draft: bool,
    pub published: bool,
    #[serde(skip)]
    #[cfg(feature = "microvm")]
    pub vm: Option<MachineId>,
    pub listening: bool,
    /// The host now reserves the approved TCP port for a Lumi listener.
    pub reserved: bool,
}

impl Record {
    /// Project-bound MCP output omits the owner's identity and review controls.
    pub(crate) fn for_agent(&self) -> Value {
        json!({"service":self.request.service,"protocol":self.request.protocol,"port":self.request.port,
            "status":self.status,"automatic":self.automatic,"listen":self.listen,"matchesDraft":self.draft,
            "matchesPublication":self.published})
    }
}

impl Workspace {
    /// Standalone MCP callers operate on the last saved draft. During a Pi
    /// turn the new export may only exist in the guest until save_turn commits.
    /// Returns false only when the saved export does not match the request.
    pub(crate) fn request_saved_port(&self, id: MachineId, request: &PortRequest) -> Result<bool> {
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let config = tx.query_row(
            "SELECT services FROM network_machines WHERE project=?1 AND NOT published",
            [id],
            |row| row.get(0),
        )?;
        if !request.matches(&config) {
            return Ok(false);
        }
        request.insert(&tx, id)?;
        tx.commit()?;
        Ok(true)
    }

    /// The studio supplies an owner filter unless the host has granted
    /// operator access. An MCP channel always supplies its bound project.
    pub(crate) fn port_requests(
        &self,
        project: Option<MachineId>,
        owner: Option<&str>,
    ) -> Result<Vec<Record>> {
        let db = self.connect()?;
        let mut query = db.prepare(
            "SELECT r.id, r.project, d.title, d.owner, r.service, r.protocol, r.port, r.reason,
                    r.status, r.listen, d.services, p.services, p.vm, a.outcome
             FROM port_requests r JOIN network_machines d ON d.vm=r.project AND NOT d.published
             LEFT JOIN port_auto a ON a.request=r.id
             LEFT JOIN network_machines p ON p.project=r.project AND p.published AND p.active
             WHERE (?1 IS NULL OR r.project=?1) AND (?2 IS NULL OR d.owner=?2)
             ORDER BY r.status='pending' DESC, r.id DESC",
        )?;
        let mut rows = query.query(params![project, owner])?;
        let mut records = vec![];
        while let Some(row) = rows.next()? {
            let request = PortRequest {
                service: row.get(4)?,
                protocol: row.get(5)?,
                port: row.get(6)?,
                reason: row.get(7)?,
            };
            let draft: services::Config = row.get(10)?;
            let published: Option<services::Config> = row.get(11)?;
            records.push(Record {
                id: row.get(0)?,
                project: row.get(1)?,
                title: row.get(2)?,
                owner: row.get(3)?,
                status: row.get(8)?,
                automatic: row.get(13)?,
                listen: row
                    .get::<_, Option<String>>(9)?
                    .map(|s| s.parse())
                    .transpose()?,
                draft: request.matches(&draft),
                published: published.is_some_and(|config| request.matches(&config)),
                #[cfg(feature = "microvm")]
                vm: row.get(12)?,
                listening: false,
                reserved: false,
                request,
            });
        }
        Ok(records)
    }

    #[cfg(feature = "microvm")]
    pub(crate) fn request_project(&self, id: i64) -> Result<Option<MachineId>> {
        Ok(self
            .connect()?
            .query_row("SELECT project FROM port_requests WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .optional()?)
    }
}
