//! Host-only decisions on project-bound port requests. Publishing and review
//! take the same locks in the same order. Neither reviewing a request nor
//! registering its socket needs to wake a VM.
use super::*;
use crate::ports::{Record, Status};
use rusqlite::params;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
pub(crate) enum Decision {
    Approve {
        listen: SocketAddrV4,
        expected: Status,
    },
    Deny,
    Revoke,
}

/// Use the stable OIDC issuer/subject ID. Never infer authority from a
/// display name, an app owner, or the shared local session.
pub(in crate::machines) fn network_operators() -> HashSet<String> {
    std::env::var("LUMI_NETWORK_OPERATORS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|id| id.starts_with("oidc-"))
        .map(String::from)
        .collect()
}

impl Forwards {
    fn contains(&self, binding: Binding) -> bool {
        self.entries
            .values()
            .flatten()
            .any(|f| (f.protocol, f.listen) == binding)
    }

    fn with_approvals(mut self, site: &Workspace) -> Result<Self> {
        let mut bindings: HashSet<_> = self
            .entries
            .values()
            .flatten()
            .map(|f| (f.protocol, f.listen))
            .collect();
        let db = site.connect()?;
        let mut query = db.prepare(
            "SELECT project, service, protocol, port, listen FROM port_requests WHERE status='approved'")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let forward = Forward {
                project: row.get(0)?,
                service: row.get(1)?,
                protocol: row.get(2)?,
                guest_port: Some(row.get(3)?),
                listen: row.get::<_, String>(4)?.parse()?,
            };
            // A listener may have moved since approval. Leave the decision in
            // SQLite so an operator can revoke it from the running studio.
            if self.is_reserved(forward.protocol, forward.listen) {
                continue;
            }
            ensure!(
                valid_address(forward.listen)
                    && bindings.insert((forward.protocol, forward.listen)),
                "A port in LUMI_FORWARDS_FILE conflicts with an approved port request."
            );
            self.entries
                .entry(forward.project)
                .or_default()
                .push(forward);
        }
        Ok(self)
    }
}

impl Pool {
    pub(in crate::machines) async fn forwards(&self) -> Result<Forwards> {
        let file = self.0.forwards.clone();
        self.storage(move |site| file.with_approvals(site)).await
    }

    pub(in crate::machines) async fn requests(&self, user: String) -> Result<(bool, Vec<Record>)> {
        let operator = self.0.network_operators.contains(&user);
        let mut records = self
            .storage(move |site| site.port_requests(None, (!operator).then_some(user.as_str())))
            .await?;
        for r in &mut records {
            let Some(address) = r.listen else { continue };
            if self.0.forwards.is_reserved(r.request.protocol, address) {
                r.reserved = true;
                continue;
            }
            if let (true, Some(vm)) = (r.published, r.vm) {
                let unit = self.0.units.lock().await.get(&vm).cloned();
                if let Some(unit) = unit {
                    r.listening = unit
                        .state
                        .lock()
                        .await
                        .ports
                        .bound
                        .contains_key(&(r.request.protocol, address));
                }
            }
        }
        Ok((operator, records))
    }

    pub(crate) async fn review_port(
        &self,
        user: &str,
        id: i64,
        decision: Decision,
    ) -> Result<Value> {
        ensure!(
            self.0.network_operators.contains(user),
            ProjectError::OperatorRequired
        );
        let missing = ProjectError::NotFound("Port request unavailable.");
        let project = self
            .storage(move |site| site.request_project(id))
            .await?
            .context(missing)?;
        let source = self.unit(project).await?;
        let _edit = source.edit.try_lock().context(ProjectError::Conflict(
            "Wait for the current edit to finish.",
        ))?;
        let record = self
            .storage(move |site| {
                site.port_requests(Some(project), None)?
                    .into_iter()
                    .find(|r| r.id == id)
                    .context(missing)
            })
            .await?;
        self.apply_decision(record, decision, None).await
    }

    /// The caller holds the draft edit lock. A policy decision also checks
    /// that the same policy is still in force when the approval commits.
    pub(super) async fn apply_decision(
        &self,
        record: Record,
        decision: Decision,
        policy_revision: Option<i64>,
    ) -> Result<Value> {
        let id = record.id;
        let project = record.project;
        let missing = ProjectError::NotFound("Port request unavailable.");
        let stale = ProjectError::Conflict("This request changed. Refresh Network and try again.");
        let (expected, status, address) = match decision {
            Decision::Approve { listen, expected } => {
                ensure!(expected != Status::Approved, stale);
                ensure!(
                    record.draft || record.published,
                    ProjectError::Conflict("This service has changed. Check the current export.")
                );
                self.0
                    .forwards
                    .check_port(record.request.protocol, listen)?;
                ensure!(
                    valid_address(listen),
                    ProjectError::BadRequest(
                        "Choose a specific IPv4 address and a port from 1024 to 65535."
                    )
                );
                ensure!(
                    !self.0.forwards.contains((record.request.protocol, listen)),
                    ProjectError::Conflict("This host port is assigned in the forwarding file.")
                );
                (expected, Status::Approved, Some(listen))
            }
            Decision::Deny => (Status::Pending, Status::Denied, None),
            Decision::Revoke => (Status::Approved, Status::Revoked, None),
        };
        ensure!(record.status == expected, stale);
        let active = if record.published {
            let unit = self.publication_unit(record.vm.context(missing)?).await?;
            let live = unit.state.clone().lock_owned().await;
            self.ensure_open()?;
            Some((unit, live))
        } else {
            None
        };
        // Reserve before changing the decision. A bind failure leaves the
        // request pending and all existing connections untouched.
        let protocol = record.request.protocol;
        let ready = if let Some(listen) = address
            && (active.is_some() || policy_revision.is_some())
        {
            let key = (protocol, listen);
            let socket = Reserved::bind(key).map_err(|e| unavailable(key, e))?;
            // For unpublished automatic requests, only probe availability.
            // Release the socket until the owner publishes the service.
            active
                .as_ref()
                .map(|_| Reservation(vec![(key, record.request.port, socket)]).listen())
                .transpose()?
        } else {
            None
        };
        self.storage(move |site| {
            let mut db = site.connect()?;
            let tx = db.transaction()?;
            if let Some(revision) = policy_revision {
                let queued = tx.execute(
                    "UPDATE port_auto SET outcome='accepted' WHERE request=?1 AND outcome='queued'
                     AND EXISTS (SELECT 1 FROM port_policy WHERE revision=?2 AND address IS NOT NULL)",
                    params![id, revision],
                )?;
                ensure!(queued == 1, stale);
            } else {
                tx.execute("DELETE FROM port_auto WHERE request=?1", [id])?;
            }
            let changed = tx.execute(
                "UPDATE OR IGNORE port_requests SET status=?1, listen=?2
                 WHERE id=?3 AND project=?4 AND status=?5",
                params![status.as_ref(), address.map(|a| a.to_string()), id, project, expected.as_ref()],
            )?;
            ensure!(
                changed == 1,
                ProjectError::Conflict("This address is already assigned or the request changed. Refresh Network and try again.")
            );
            tx.commit()?;
            Ok(())
        })
        .await?;
        if let Some((unit, mut live)) = active {
            if let Some(ready) = ready {
                live.ports.add(ready, self, &unit);
            } else if let Some(old) = record.listen {
                live.ports.remove((protocol, old)).await;
            }
        }
        tracing::info!(request_id=id, project_id=%project, status=status.as_ref(), automatic=policy_revision.is_some(), "Reviewed host port request");
        Ok(json!({"status":status,"listen":address}))
    }
}
