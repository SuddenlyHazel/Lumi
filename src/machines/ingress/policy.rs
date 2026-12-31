//! Only the serving host can approve a port. Pi and standalone MCP clients
//! enqueue new requests in SQLite, so neither needs the operator's authority.
use super::*;
use crate::ports::{Automatic, Status};
use rusqlite::params;
use std::net::Ipv4Addr;

/// One operator-selected host IP for all new requests. None means manual
/// review. Applying a policy change leaves prior decisions in place.
#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PortPolicy {
    revision: i64,
    pub(in crate::machines) auto_accept: Option<Ipv4Addr>,
}

impl Pool {
    /// The host holds the exclusive workspace lock. Cache its policy so that
    /// manual mode never polls the database for standalone MCP clients.
    pub(in crate::machines) async fn load_port_policy(&self) -> Result<()> {
        *self.0.port_policy.lock().await = self
            .storage(|site| {
                let (revision, address): (i64, Option<String>) = site.connect()?.query_row(
                    "SELECT revision,address FROM port_policy WHERE id=1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                Ok(PortPolicy {
                    revision,
                    auto_accept: address.map(|s| s.parse()).transpose()?,
                })
            })
            .await?;
        Ok(())
    }

    pub(crate) async fn set_port_policy(&self, user: &str, input: PortPolicy) -> Result<Value> {
        ensure!(
            self.0.network_operators.contains(user),
            ProjectError::OperatorRequired
        );
        if let Some(ip) = input.auto_accept {
            ensure!(
                valid_ip(ip) && net::UdpSocket::bind((ip, 0)).is_ok(),
                ProjectError::BadRequest("Choose a specific IPv4 address assigned to this host.")
            );
        }
        let mut policy = self.0.port_policy.lock().await;
        let stale = ProjectError::Conflict(
            "Another operator changed the policy. Refresh Network and try again.",
        );
        ensure!(input.revision == policy.revision, stale);
        if input.auto_accept != policy.auto_accept {
            self.storage(move |site| {
                let mut db = site.connect()?;
                let tx = db.transaction()?;
                let changed = tx.execute(
                    "UPDATE port_policy SET address=?1, revision=revision+1 WHERE id=1 AND revision=?2",
                    params![input.auto_accept.map(|ip| ip.to_string()),input.revision],
                )?;
                ensure!(changed == 1, stale);
                // Never reinterpret outstanding work under a new policy.
                tx.execute("DELETE FROM port_auto WHERE outcome='queued'", [])?;
                tx.commit()?;
                Ok(())
            }).await?;
            policy.auto_accept = input.auto_accept;
            policy.revision += 1;
            tracing::info!(revision=policy.revision, auto_accept=?policy.auto_accept, "Changed port request policy");
        }
        Ok(json!(*policy))
    }

    /// Handle requests committed by another process or left by an interrupted
    /// turn. Busy drafts keep their place until the next maintenance pass.
    pub(in crate::machines) async fn process_port_requests(&self) {
        if self.0.port_policy.lock().await.auto_accept.is_none() {
            return;
        }
        let projects = self
            .storage(|site| {
                let db = site.connect()?;
                let mut query = db.prepare(
                    "SELECT r.project FROM port_auto a JOIN port_requests r ON r.id=a.request
                 WHERE a.outcome='queued' GROUP BY r.project ORDER BY min(r.id)",
                )?;
                Ok(query
                    .query_map([], |r| r.get::<_, MachineId>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await;
        let Ok(projects) = projects else {
            tracing::warn!("Could not read pending automatic port requests");
            return;
        };
        for project in projects {
            let Ok(unit) = self.unit(project).await else {
                continue;
            };
            let Ok(_guard) = unit.edit.try_lock() else {
                continue;
            };
            self.accept_requests(project).await;
        }
    }

    /// Complete Pi's requests before returning the saved turn. The edit
    /// already owns the same lock taken by publication and manual review.
    pub(crate) async fn accept_edit_ports(&self, edit: &Edit) {
        self.accept_requests(edit.lease.unit.id).await;
    }

    async fn accept_requests(&self, project: MachineId) {
        let policy = *self.0.port_policy.lock().await;
        let Some(ip) = policy.auto_accept else { return };
        let Ok(records) = self
            .storage(move |site| site.port_requests(Some(project), None))
            .await
        else {
            tracing::warn!(project_id=%project, "Could not read port requests");
            return;
        };
        for record in records
            .into_iter()
            .rev()
            .filter(|r| r.automatic == Some(Automatic::Queued))
        {
            let id = record.id;
            let decision = Decision::Approve {
                listen: SocketAddrV4::new(ip, record.request.port),
                expected: Status::Pending,
            };
            let result = if record.draft && record.owner != "local" {
                self.apply_decision(record, decision, Some(policy.revision))
                    .await
            } else {
                Err(ProjectError::Conflict("The saved service changed.").into())
            };
            let Err(error) = result else { continue };
            // A collision needs an operator to select a different address.
            // Never silently claim a port later when another program exits.
            if matches!(
                error.downcast_ref::<ProjectError>(),
                Some(
                    ProjectError::Conflict(_)
                        | ProjectError::PortUnavailable { .. }
                        | ProjectError::BadRequest(_)
                )
            ) {
                let blocked = self.storage(move |site| {
                    Ok(site.connect()?.execute(
                        "UPDATE port_auto SET outcome='blocked' WHERE request=?1 AND outcome='queued'
                         AND EXISTS (SELECT 1 FROM port_policy WHERE revision=?2)",
                        params![id, policy.revision],
                    )?)
                }).await;
                match blocked {
                    Ok(0) => (), // An operator changed the policy or decided the request.
                    Ok(_) => {
                        tracing::info!(request_id=id, project_id=%project, "Port requires manual review")
                    }
                    Err(_) => {
                        tracing::warn!(request_id=id, project_id=%project, "Could not save automatic port conflict")
                    }
                }
            } else {
                tracing::warn!(request_id=id, project_id=%project, "Automatic port review deferred");
            }
        }
    }
}
