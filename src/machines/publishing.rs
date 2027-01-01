//! A publication's disk holds the accepted Git trees and /data. Only a new
//! publish exports files from the draft. Wakes, recovery and rollback can all
//! run with the draft offline.
use super::*;
use crate::{auth::Auth, services::Config, store::publications::Publication};

#[derive(Deserialize)]
pub(super) struct Export {
    pub(super) commit: String,
    pub(super) bundle: String,
    pub(super) services: Option<Value>,
}

impl Export {
    pub(super) fn parse(bytes: &[u8]) -> Result<Self> {
        let export: Self = serde_json::from_slice(bytes)?;
        ensure!(
            crate::store::valid_commit(&export.commit),
            "Invalid published Git commit."
        );
        Ok(export)
    }
}

#[derive(Deserialize)]
pub(super) struct Receipt {
    pub(super) commit: String,
}

/// An accepted request pins its source and the previous publication before
/// any work starts. The draft edit lock stays held across the whole attempt.
struct Deployment {
    project: MachineId,
    attempt: String,
    revision: i64,
    owner: String,
    version: i64,
    source: String,
    rollback: Option<(String, bool)>,
    previous: Option<Publication>,
    availability: &'static str,
}

struct Candidate {
    commit: String,
    network: bool,
    bundle: Option<String>,
}

enum Launch<'a> {
    Wake(&'static str),
    Recover,
    Install {
        job: &'a Deployment,
        config: Config,
        bundle: Option<String>,
    },
}

fn install_request(commit: &str, previous: Option<&str>, bundle: Option<String>) -> Value {
    let mut input = json!({"deployment":true, "commit":commit, "previous":previous});
    if let Some(bundle) = bundle {
        input["bundle"] = Value::String(bundle);
    } else {
        input["rollback"] = json!(true);
    }
    input
}

impl Deployment {
    fn accept(
        site: &Workspace,
        project: MachineId,
        revision: i64,
        owner: String,
        rollback_id: Option<String>,
        expected: Option<String>,
    ) -> Result<Self> {
        ensure!(
            owner != "local" && site.owns(project, &owner)?,
            ProjectError::NotFound("Project unavailable.")
        );
        let (version, source, rollback, kind) = if let Some(id) = rollback_id {
            let (version, source, release, network) = site.rollback_release(project, &id)?;
            (version, source, Some((release, network)), "rollback")
        } else {
            let app = site.app(project)?;
            ensure!(
                app.version > 0 && app.ready,
                ProjectError::Conflict("Finish setting up the app before publishing.")
            );
            let source = app
                .commit
                .context(ProjectError::Conflict("No saved version is available."))?;
            (app.version, source, None, "publish")
        };
        let previous = site.publication(project)?;
        let active = previous.as_ref().filter(|p| p.active);
        if let Some(expected) = expected {
            let current = active.map(Publication::tag);
            ensure!(
                current.as_deref().unwrap_or("unpublished") == expected,
                ProjectError::Conflict("The published app changed. Reopen Publish to review it.")
            );
        }
        let availability = if active.is_some() {
            "unchanged"
        } else {
            "unpublished"
        };
        let attempt = site.start_deployment(project, revision, version, &source, kind)?;
        Ok(Self {
            project,
            attempt,
            revision,
            owner,
            version,
            source,
            rollback,
            previous,
            availability,
        })
    }

    async fn run(
        &mut self,
        pool: &Pool,
        draft: Arc<Unit>,
        lock: OwnedMutexGuard<()>,
    ) -> Result<Value> {
        let id = self.project;
        pool.stage(id, &self.attempt, "prepare", "running").await?;
        let version = self.version;
        let config = pool
            .storage(move |db| db.version_services(id, version))
            .await?;
        if let Some((commit, network)) = self.rollback.take() {
            // Keep the lock but don't wake the draft or execute its build.
            pool.stage(id, &self.attempt, "prepare", "succeeded")
                .await?;
            let candidate = Candidate {
                commit,
                network,
                bundle: None,
            };
            return self.install(pool, candidate, config).await;
        }
        let edit = pool.open_edit(draft, lock).await?;
        pool.stage(id, &self.attempt, "prepare", "succeeded")
            .await?;
        let bytes = pool
            .deploy_invoke(
                id,
                &self.attempt,
                id,
                Operation::Export,
                json!({"deployment":true, "commit":self.source}),
            )
            .await?;
        let Export { commit, bundle, .. } = Export::parse(&bytes)?;
        drop(bytes);
        // A standalone MCP client may have requested a port just before publish.
        pool.accept_edit_ports(&edit).await;
        let candidate = Candidate {
            commit,
            network: edit.network,
            bundle: Some(bundle),
        };
        self.install(pool, candidate, config).await
    }

    async fn install(
        &mut self,
        pool: &Pool,
        candidate: Candidate,
        config: Config,
    ) -> Result<Value> {
        let id = self.project;
        pool.stage(id, &self.attempt, "reserve", "running").await?;
        let forwards = pool.forwards().await?;
        let u = pool
            .publication_target(self.previous.as_ref().map(|p| p.id))
            .await?;
        let dest = u.id;
        let mut live = u.state.lock().await;
        // A busy port or a full host must not take a working release offline.
        let had_slot = live.slot.is_some();
        let active = self.previous.as_ref().is_some_and(|p| p.active);
        let reservation = async {
            pool.ensure_open()?;
            let ports = live.ports.reserve(&forwards, id, &config)?;
            pool.reserve(&mut live).await?;
            pool.stage(id, &self.attempt, "reserve", "succeeded")
                .await?;
            pool.stage(id, &self.attempt, "boot", "running").await?;
            let attempt = self.attempt.clone();
            pool.storage(move |db| db.stage_target(id, &attempt, dest))
                .await?;
            if active {
                self.availability = "unknown";
            }
            Ok::<_, anyhow::Error>(ports)
        }
        .await;
        let ports = match reservation {
            Ok(ports) => ports,
            Err(error) => {
                if !had_slot {
                    live.slot.take();
                }
                if self.previous.is_none() {
                    pool.discard_allocation(dest).await;
                    pool.0.units.lock().await.remove(&dest);
                }
                return Err(error);
            }
        };

        if !active {
            live.prefs.always = false;
        }
        let Candidate {
            commit,
            network,
            bundle,
        } = candidate;
        let result = async {
            if self.previous.is_some() {
                pool.retire_boot(dest, &mut live, Operation::Stop).await?;
                live.prefs.wakeable = false;
            }
            let launch = Launch::Install {
                job: self,
                config,
                bundle,
            };
            pool.start_release(&u, &mut live, &commit, network, launch)
                .await?;
            let ports = ports.listen()?;
            let (revision, version) = (self.revision, self.version);
            let (owner, attempt) = (self.owner.clone(), self.attempt.clone());
            let publication = pool
                .storage(move |db| {
                    db.save_deployed_publication(
                        id, revision, &owner, dest, version, &commit, network, &attempt,
                    )
                })
                .await?;
            Ok::<_, anyhow::Error>((publication, ports))
        }
        .await;
        match result {
            Ok((publication, ports)) => {
                live.invalidated = Some(Instant::now());
                live.ports.replace(ports, pool, &u).await;
                u.node.clear_error();
                if let Some(running) = &live.running {
                    pool.listen(dest, &running.link);
                }
                tracing::info!(app_id = %dest, version = self.version, "Published app");
                Ok(publication.studio())
            }
            Err(error) => {
                self.recover(pool, &u, &mut live, active).await;
                Err(error)
            }
        }
    }

    async fn recover(&mut self, pool: &Pool, u: &Unit, live: &mut Live, active: bool) {
        // Diagnostics must never get in the way of recovering the serving VM.
        let dest = u.id;
        let id = self.project;
        let stage = if active { "recover" } else { "cleanup" };
        let _ = pool.stage(id, &self.attempt, stage, "running").await;
        live.disconnect();
        let stop =
            async { invoke(pool.root(dest).await?, dest, Operation::StopRunning, None).await };
        let stopped = stop.await.is_ok();
        let ok = if active {
            // Re-read SQLite in case the host lost the acknowledgement to a
            // successful save. Verify the accepted server and checked jobs.
            let restored = stopped && pool.reopen(u, live, Launch::Recover).await.is_ok();
            if restored {
                self.availability = "restored";
            } else {
                self.availability = if stopped { "unavailable" } else { "unknown" };
                tracing::error!(app_id = %dest, "Could not verify the published app");
                if let Some(root) = pool.0.root.get()
                    && invoke(root, dest, Operation::StopRunning, None)
                        .await
                        .is_ok()
                {
                    live.release_if_auto();
                }
            }
            restored
        } else if stopped {
            live.slot.take();
            // Only a failed *first* publication has a disposable disk.
            if self.previous.is_none()
                && matches!(
                    pool.storage(move |site| site.publication(id)).await,
                    Ok(None)
                )
            {
                let discarded = if let Some(root) = pool.0.root.get() {
                    invoke(root, dest, Operation::DiscardRelease, None)
                        .await
                        .is_ok()
                } else {
                    false
                };
                if discarded {
                    pool.discard_allocation(dest).await;
                }
                pool.0.units.lock().await.remove(&dest);
                discarded
            } else {
                true
            }
        } else {
            false
        };
        let status = if ok { "succeeded" } else { "failed" };
        let _ = pool.stage(id, &self.attempt, stage, status).await;
    }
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

    /// A release is only attached to the services declared by its exact
    /// saved version. Imports start forwarding after SQLite accepts it.
    async fn start_release(
        &self,
        u: &Unit,
        live: &mut Live,
        commit: &str,
        network: bool,
        launch: Launch<'_>,
    ) -> Result<()> {
        let root = self.root(u.id).await?;
        let create = matches!(&launch, Launch::Install { job, .. } if job.previous.is_none());
        let boot: BootReceipt = serde_json::from_slice(
            &invoke(
                root,
                u.id,
                Operation::BootRelease,
                Some(json!({"network":network,"create":create})),
            )
            .await?,
        )?;
        let reason = match &launch {
            Launch::Wake(why) => *why,
            Launch::Recover => "deployment recovery",
            Launch::Install { bundle: None, .. } => "rollback",
            Launch::Install { .. } => "publish",
        };
        let (link, bytes) = match launch {
            Launch::Install {
                job,
                config,
                bundle,
            } => {
                let link =
                    network::Link::configure(&u.node, &self.0.site, u.id, boot.network, config)
                        .await?;
                self.stage(job.project, &job.attempt, "boot", "succeeded")
                    .await?;
                let previous = job.previous.as_ref().map(|p| p.release_commit.as_str());
                let input = install_request(commit, previous, bundle);
                let bytes = self
                    .deploy_invoke(job.project, &job.attempt, u.id, Operation::Release, input)
                    .await?;
                self.stage(job.project, &job.attempt, "activate", "running")
                    .await?;
                (link, bytes)
            }
            Launch::Wake(_) | Launch::Recover => {
                let link = self.attach(u, boot.network).await?;
                let mut request = json!({"commit":commit});
                if matches!(launch, Launch::Recover) {
                    request["recover"] = json!(true);
                }
                (
                    link,
                    invoke(root, u.id, Operation::Release, Some(request)).await?,
                )
            }
        };
        let receipt: Receipt = serde_json::from_slice(&bytes)?;
        ensure!(receipt.commit == commit, "Unexpected published Git commit.");
        live.prefs.network = network;
        self.register(u, live, boot.port, link, reason).await
    }

    pub(super) async fn wake_release(
        &self,
        u: &Unit,
        live: &mut Live,
        reason: &'static str,
    ) -> Result<()> {
        self.reopen(u, live, Launch::Wake(reason)).await
    }

    async fn reopen(&self, u: &Unit, live: &mut Live, launch: Launch<'_>) -> Result<()> {
        let id = u.id;
        let (commit, network) = self
            .storage(move |site| site.release(id))
            .await?
            .context("App unavailable.")?;
        self.start_release(u, live, &commit, network, launch)
            .await?;
        if let Some(running) = &live.running {
            self.listen(id, &running.link);
        }
        Ok(())
    }

    /// The studio can leave as soon as the attempt has been durably accepted.
    /// The synchronous publish endpoint waits on the exact same task.
    #[tracing::instrument(name = "vm.publish", skip_all, fields(project_id = %id))]
    pub async fn start_deployment(
        &self,
        id: MachineId,
        revision: i64,
        owner: String,
        rollback_id: Option<String>,
        expected: Option<String>,
    ) -> Result<(String, tokio::task::JoinHandle<Result<Value>>)> {
        let draft = self.unit(id).await?;
        let lock = draft
            .edit
            .clone()
            .try_lock_owned()
            .context(ProjectError::Conflict(
                "Wait for the current edit or deployment to finish.",
            ))?;
        let mut job = self
            .storage(move |site| {
                Deployment::accept(site, id, revision, owner, rollback_id, expected)
            })
            .await?;
        let attempt = job.attempt.clone();
        let pool = self.clone();
        let run = async move {
            let error = match job.run(&pool, draft, lock).await {
                Ok(publication) => return Ok(publication),
                Err(error) => ProjectError::from(error),
            };
            let message = error.to_string();
            pool.storage(move |db| {
                db.finish_deployment(id, &job.attempt, "failed", job.availability, Some(&message))
            })
            .await
            .inspect_err(|_| {
                tracing::error!(project_id = %id, "Could not record deployment failure");
            })?;
            Err(error.into())
        };
        Ok((attempt, tokio::spawn(run.in_current_span())))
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
                ProjectError::Conflict(
                    "The published app changed. Reopen it to review the current release."
                )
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
        Ok(publication.studio())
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
    fn rollback_transfers_only_the_saved_release_id() {
        let rollback = install_request("old", Some("current"), None);
        assert_eq!(
            rollback,
            json!({
                "deployment":true,"rollback":true,"commit":"old","previous":"current"
            })
        );
        let install = install_request("new", None, Some("transfer".into()));
        assert_eq!(
            install,
            json!({
                "deployment":true,"commit":"new","previous":null,"bundle":"transfer"
            })
        );
    }
}
