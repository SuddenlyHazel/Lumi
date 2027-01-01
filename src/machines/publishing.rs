//! Run a published app in a separate VM from its draft.
//! Publishing transfers one saved tree. Normal startup only needs the
//! published VM's disk and the accepted release ID recorded by the host.
use super::*;
use crate::auth::Auth;

/// Git bundle exported by the draft VM for installation in the published VM.
#[derive(Deserialize)]
struct Export {
    commit: String,
    bundle: String,
}

impl Edit {
    /// Package the saved tree as a parentless commit so the published VM
    /// gets the selected files without the draft's Git history.
    async fn export_release(&self, draft_commit: &str) -> Result<Export> {
        let bytes = invoke(
            &self.root,
            self.lease.unit.id,
            Operation::Export,
            Some(json!({"commit": draft_commit})),
        )
        .await
        .context("Could not package the saved version. Check the project's Git files.")?;
        let export: Export = serde_json::from_slice(&bytes)?;
        ensure!(
            crate::store::valid_commit(&export.commit),
            "Invalid published Git commit."
        );
        Ok(export)
    }
}

/// Startup uses an existing commit. An installation also carries the new
/// bundle and the last accepted release to recover before applying it.
#[derive(Serialize)]
struct Release<'a> {
    commit: &'a str,
    #[serde(flatten)]
    installation: Option<Installation<'a>>,
}

#[derive(Serialize)]
struct Installation<'a> {
    /// Stage the accepted draft's imports before starting the new app.
    #[serde(skip)]
    source: MachineId,
    previous: Option<&'a str>,
    bundle: String,
}

#[derive(Deserialize)]
struct Receipt {
    commit: String,
}

impl Pool {
    /// Find or create the published VM's [`Unit`] using the publication ID.
    pub(super) async fn publication_unit(&self, id: MachineId) -> Result<Arc<Unit>> {
        let mut units = self.0.units.lock().await;
        self.ensure_open()?;
        let unit = units
            .entry(id)
            .or_insert_with(|| Unit::new(id, true, Preferences::default()));
        ensure!(unit.published, "App address is already in use.");
        Ok(unit.clone())
    }

    /// Reuse a publication's identity across updates. If shutdown wins
    /// the race to register a new VM, release its unused key.
    async fn publication_target(&self, previous: Option<MachineId>) -> Result<Arc<Unit>> {
        if let Some(id) = previous {
            return self.publication_unit(id).await;
        }
        let id = self.storage(Workspace::new_machine_id).await?;
        let unit = self.publication_unit(id).await;
        if unit.is_err() {
            self.discard_allocation(id).await;
        }
        unit
    }

    /// Only the first publication may create a disk. A missing existing
    /// release must be recovered from a backup, never silently replaced.
    async fn start_release(
        &self,
        u: &Unit,
        live: &mut Live,
        release: Release<'_>,
        network: bool,
    ) -> Result<()> {
        let root = self.root(u.id).await?;
        let install = release.installation.as_ref();
        let create = install.is_some_and(|i| i.previous.is_none());
        let source = install.map(|i| i.source);
        let boot: BootReceipt = serde_json::from_slice(
            &invoke(
                root,
                u.id,
                Operation::BootRelease,
                Some(json!({"network":network,"create":create})),
            )
            .await?,
        )?;
        // Incoming and outgoing service traffic must acquire this lifecycle
        // lock before forwarding. Failed candidates lose their attachment.
        let link = self.attach(u, source.unwrap_or(u.id), boot.network).await?;
        let expected = release.commit;
        let request = serde_json::to_value(release)?;
        let receipt: Receipt =
            serde_json::from_slice(&invoke(root, u.id, Operation::Release, Some(request)).await?)?;
        ensure!(
            receipt.commit == expected,
            "Unexpected published Git commit."
        );
        // The owner controls the published VM independently of the draft.
        live.prefs.network = network;
        self.register(u, live, boot.port, link).await
    }

    /// Wake the published VM with the last accepted release. Checking the
    /// publication under the lifecycle lock prevents a queued request from
    /// waking the VM after the owner unpublishes the app.
    pub(super) async fn wake_release(&self, u: &Unit, live: &mut Live) -> Result<()> {
        let id = u.id;
        let (commit, network) = self
            .storage(move |site| site.release(id))
            .await?
            .context("App unavailable.")?;
        let release = Release {
            commit: &commit,
            installation: None,
        };
        let result = self.start_release(u, live, release, network).await;
        if result.is_ok()
            && let Some(running) = &live.running
        {
            self.listen(id, &running.link);
        }
        result
    }

    /// Publish a saved draft version to a separate VM.
    ///
    /// Updates stop the published VM before installation and reuse its ID
    /// and data volume. If an update fails, Lumi tries to reopen the release
    /// recorded in SQLite.
    #[tracing::instrument(name = "vm.publish", skip_all, fields(project_id = %id))]
    pub async fn publish(&self, id: MachineId, revision: i64, owner: String) -> Result<Value> {
        let eligible = |app: &crate::store::App| app.version > 0 && app.ready;
        let unfinished = ProjectError::Conflict("Finish setting up the app before publishing.");
        let owner = self
            .storage(move |site| {
                ensure!(
                    owner != "local" && site.owns(id, &owner)?,
                    ProjectError::NotFound("Project unavailable.")
                );
                ensure!(eligible(&site.app(id)?), unfinished);
                Ok(owner)
            })
            .await?;
        // Recheck the revision after taking the lease and on save.
        let edit = self.edit(id).await?;
        let (draft_commit, version, config) = self
            .storage(move |site| {
                ensure!(
                    site.read(id)?.is_some_and(|p| p.revision == revision),
                    ProjectError::Conflict("Project changed. Reopen it before publishing.")
                );
                let app = site.app(id)?;
                ensure!(eligible(&app), unfinished);
                Ok((
                    app.commit
                        .context(ProjectError::Conflict("No saved version is available."))?,
                    app.version,
                    site.service_config(id)?,
                ))
            })
            .await?;
        let network = edit.network;
        let Export { commit, bundle } = edit.export_release(&draft_commit).await?;
        // A standalone MCP client may have requested a port just before publish.
        self.accept_edit_ports(&edit).await;
        let forwards = self.forwards().await?;
        let previous = self.storage(move |site| site.publication(id)).await?;
        let u = self
            .publication_target(previous.as_ref().map(|app| app.id))
            .await?;
        let dest = u.id;
        let mut live = u.state.lock().await;
        // An unavailable host port must not take a working release offline.
        let reservation = async {
            self.ensure_open()?;
            let ports = live.ports.reserve(&forwards, id, &config)?;
            self.reserve(&mut live).await?;
            Ok::<_, anyhow::Error>(ports)
        }
        .await;
        let ports = match reservation {
            Ok(ports) => ports,
            Err(error) => {
                if previous.is_none() {
                    self.discard_allocation(dest).await;
                    self.0.units.lock().await.remove(&dest);
                }
                return Err(error);
            }
        };
        // Block new proxy requests and stop the old server and its jobs
        // before replacing files. Never touch the published /data volume.
        if !previous.as_ref().is_some_and(|p| p.active) {
            live.prefs.always = false;
        }
        if previous.is_some() {
            self.retire_boot(dest, &mut live, Operation::Stop)
                .await
                .context("Could not stop the previous release. Try publishing again.")?;
            live.prefs.wakeable = false;
        }
        let result = async {
            let release = Release {
                commit: &commit,
                installation: Some(Installation {
                    source: id,
                    previous: previous.as_ref().map(|p| p.release_commit.as_str()),
                    bundle,
                }),
            };
            self.start_release(&u, &mut live, release, network)
                .await
                .context(
                    "Could not start this version. Check the app's dependencies and start command.",
                )?;
            let ports = ports.listen()?;
            let publication = self
                .storage(move |db| {
                    db.save_publication(id, revision, &owner, dest, version, &commit, network)
                })
                .await
                .context("Could not save this publication. Reopen the project and try again.")?;
            Ok::<_, anyhow::Error>((publication, ports))
        }
        .await;
        match result {
            Ok((publication, ports)) => {
                live.invalidated = Some(Instant::now());
                live.ports.replace(ports, self, &u).await;
                // A successful republish can repair a host port conflict
                // without waiting for a client to try the service.
                u.node.clear_error();
                if let Some(running) = &live.running {
                    self.listen(dest, &running.link);
                }
                tracing::info!(app_id = %dest, version, "Published app");
                Ok(json!(publication))
            }
            Err(e) => {
                live.disconnect();
                let stopped = invoke(&edit.root, dest, Operation::StopRunning, None).await;
                if stopped.is_ok() && !previous.as_ref().is_some_and(|p| p.active) {
                    live.slot.take();
                }
                // Delete only a newly allocated VM whose first publication failed.
                // A failed update must retain the same disk and records.
                if previous.is_none()
                    && matches!(
                        self.storage(move |site| site.publication(id)).await,
                        Ok(None)
                    )
                {
                    if stopped.is_ok()
                        && invoke(&edit.root, dest, Operation::DiscardRelease, None)
                            .await
                            .is_ok()
                    {
                        self.discard_allocation(dest).await;
                    }
                    // Keep the reservation if the worker could still be alive.
                    if stopped.is_ok() {
                        self.0.units.lock().await.remove(&dest);
                    }
                } else if previous.is_some_and(|p| p.active) {
                    // Reconcile with SQLite even if the save outcome was
                    // ambiguous or the guest was interrupted mid-install.
                    if self.wake(&u, &mut live, false).await.is_err() {
                        tracing::error!(app_id = %dest, "Could not reopen published app");
                    }
                }
                Err(e)
            }
        }
    }

    /// Disable the published link and revoke app sessions before stopping
    /// the published VM. Keep its disk and ID for a later publication.
    #[tracing::instrument(name = "vm.unpublish", skip_all, fields(project_id = %id))]
    pub async fn unpublish(
        &self,
        id: MachineId,
        revision: i64,
        owner: String,
        auth: Auth,
        expected: Option<String>,
    ) -> Result<Value> {
        let owner = self
            .storage(move |site| {
                ensure!(
                    owner != "local" && site.owns(id, &owner)?,
                    ProjectError::NotFound("Project unavailable.")
                );
                Ok(owner)
            })
            .await?;
        // Lock the draft without waking its VM or starting its jobs.
        let source = self.unit(id).await?;
        let _edit = source.edit.try_lock().context(ProjectError::Conflict(
            "Wait for the current edit to finish.",
        ))?;
        let current = self
            .storage(move |site| site.publication(id))
            .await?
            .context(ProjectError::NotFound("This app has not been published."))?;
        let dest = current.id;
        if let Some(expected) = expected {
            ensure!(
                current.active && current.tag() == expected,
                ProjectError::Conflict("The published app changed. Reopen Services.")
            );
        }
        let u = self.publication_unit(dest).await?;
        let mut live = u.state.lock().await;
        // Revoking a link must succeed even when every slot is in use.
        // A suspended publication keeps its checkpoint until republish.
        let publication = self
            .storage(move |site| site.unpublish(id, revision, &owner))
            .await?;
        live.disconnect();
        live.ports.close().await;
        auth.revoke_app(dest);
        live.prefs.always = false;
        live.prefs.wakeable = false;
        let persisted = self.persist(dest, live.prefs).await;
        invoke(self.root(dest).await?, dest, Operation::StopRunning, None)
            .await
            .context("The link is disabled, but the server could not stop. Check the Lumi logs.")?;
        live.slot.take();
        persisted?;
        tracing::info!(app_id = %dest, "Unpublished app");
        Ok(json!(publication))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_discards_only_the_new_publication_key() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let existing = site.new_machine_id()?;
        let pool = Pool::new(site.clone(), Default::default());
        pool.shutdown().await;

        assert!(pool.publication_target(None).await.is_err());
        assert!(pool.publication_target(Some(existing)).await.is_err());
        assert_eq!(std::fs::read_dir(site.root().join("bus-keys"))?.count(), 1);
        site.machine_key(existing)?;
        Ok(())
    }

    #[test]
    fn reopening_a_release_only_sends_its_commit() -> Result<()> {
        let commit = "1111111111111111111111111111111111111111";
        let release = Release {
            commit,
            installation: None,
        };
        assert_eq!(serde_json::to_value(release)?, json!({"commit": commit}));

        let install = Release {
            commit,
            installation: Some(Installation {
                source: MachineId::ephemeral(),
                previous: None,
                bundle: "transfer".into(),
            }),
        };
        assert_eq!(
            serde_json::to_value(install)?,
            json!({"commit": commit, "bundle": "transfer", "previous": null})
        );
        Ok(())
    }
}
