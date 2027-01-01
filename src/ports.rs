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
use rusqlite_from_row::FromRow;
use serde::de::value::{Error as DecodeError, StrDeserializer};
use std::net::SocketAddrV4;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, schemars::JsonSchema, FromRow)]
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
                self.protocol.as_ref(),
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

#[derive(strum::AsRefStr, Clone, Copy, Deserialize, Serialize, Debug, PartialEq)]
#[strum(serialize_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub(crate) enum Status {
    Pending,
    Approved,
    Denied,
    Revoked,
}

// The request columns store the same lowercase labels as the tool protocol.
// Decode from the borrowed SQLite text without allocating a JSON string.
macro_rules! sql_label {
    ($ty:ty) => {
        impl FromSql for $ty {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                Self::deserialize(StrDeserializer::<DecodeError>::new(value.as_str()?))
                    .map_err(FromSqlError::other)
            }
        }
    };
}

sql_label!(Protocol);
sql_label!(Status);
sql_label!(Automatic);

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
                    r.status, r.listen, d.services AS draft_services, p.services AS published_services, p.vm, a.outcome
             FROM port_requests r JOIN network_machines d ON d.vm=r.project AND NOT d.published
             LEFT JOIN port_auto a ON a.request=r.id
             LEFT JOIN network_machines p ON p.project=r.project AND p.published AND p.active
             WHERE (?1 IS NULL OR r.project=?1) AND (?2 IS NULL OR d.owner=?2)
             ORDER BY r.status='pending' DESC, r.id DESC",
        )?;
        let mut rows = query.query(params![project, owner])?;
        let mut records = vec![];
        while let Some(row) = rows.next()? {
            let request = PortRequest::try_from_row(row)?;
            let draft: services::Config = row.get("draft_services")?;
            let published: Option<services::Config> = row.get("published_services")?;
            records.push(Record {
                id: row.get("id")?,
                project: row.get("project")?,
                title: row.get("title")?,
                owner: row.get("owner")?,
                status: row.get("status")?,
                automatic: row.get("outcome")?,
                listen: row
                    .get::<_, Option<String>>("listen")?
                    .map(|s| s.parse())
                    .transpose()?,
                draft: request.matches(&draft),
                published: published.is_some_and(|config| request.matches(&config)),
                #[cfg(feature = "microvm")]
                vm: row.get("vm")?,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_labels_match_the_wire_format() {
        fn check<T: FromSql + Serialize>(label: &str) {
            let decoded = T::column_result(ValueRef::Text(label.as_bytes())).unwrap();
            assert_eq!(json!(decoded), label);
            assert!(T::column_result(ValueRef::Text(b"UNKNOWN")).is_err());
            assert!(T::column_result(ValueRef::Null).is_err());
        }
        check::<Protocol>("udp");
        check::<Status>("pending");
        check::<Automatic>("queued");
    }
}
