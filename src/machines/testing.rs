//! Test the working draft in a fresh, offline release VM. No project, key,
//! route, host port, binding or lifecycle settings are allocated for the test.
use super::publishing::{Export, Receipt};
use super::*;
use tokio::sync::OwnedSemaphorePermit;

/// Validate unsaved declarations just as on save, without resolving imports.
/// Only the release tree and its identity cross into the disposable VM.
fn test_installation(export: Export) -> Result<(String, Value)> {
    crate::services::Config::parse(export.services.unwrap_or_default()).context(
        ProjectError::Conflict("Check the imports and exports in lumi.json."),
    )?;
    let mut request = json!({
        "deployment":true, "test":true, "previous":null, "commit":export.commit,
    });
    request["bundle"] = Value::String(export.bundle);
    Ok((export.commit, request))
}

impl Edit {
    /// The agent relay holds the draft edit through the snapshot and awaits
    /// this task even on disconnect. Once started, cleanup also survives the
    /// caller dropping the future. Startup reaps tests left by a host crash.
    pub async fn test_deployment(&self, pool: &Pool) -> Result<Value> {
        ensure!(
            !self.lease.unit.published,
            ProjectError::BadRequest("Only drafts can run a deployment test.")
        );
        let project = self.lease.unit.id;
        let pool = pool.clone();
        tokio::spawn(async move { pool.test_draft(project).await }.in_current_span()).await?
    }
}

impl Pool {
    async fn test_draft(&self, project: MachineId) -> Result<Value> {
        self.ensure_open()?;
        let attempt = self
            .storage(move |site| {
                let draft = site
                    .read(project)?
                    .context(ProjectError::NotFound("Project unavailable."))?;
                let app = site.app(project)?;
                // This is the base of the working tree, possibly before the
                // first save. The test never advances the draft's version.
                site.start_deployment(
                    project,
                    draft.revision,
                    app.version,
                    app.commit.as_deref().unwrap_or_default(),
                    "test",
                )
            })
            .await?;
        let result = self.check_draft(project, &attempt).await;
        self.storage(move |site| {
            let error = result.err().map(|err| ProjectError::from(err).to_string());
            let status = if error.is_some() {
                "failed"
            } else {
                "succeeded"
            };
            site.finish_deployment(project, &attempt, status, "unchanged", error.as_deref())?;
            site.deployment(project, &attempt, false)?
                .context("Missing deployment test")
        })
        .await
    }

    /// Only use spare capacity. A test must never suspend a published app
    /// to make room for itself.
    fn test_slot(&self) -> Result<Option<OwnedSemaphorePermit>> {
        let Some(capacity) = &self.0.capacity else {
            return Ok(None);
        };
        let slot = capacity.slots.clone().try_acquire_owned().map_err(|_| {
            crate::monitor::refused();
            ProjectError::Capacity
        })?;
        Ok(Some(slot))
    }

    async fn check_draft(&self, project: MachineId, attempt: &str) -> Result<()> {
        self.stage(project, attempt, "prepare", "running").await?;
        let slot = self.test_slot()?;
        self.stage(project, attempt, "prepare", "succeeded").await?;
        let export = Export::parse(
            &self
                .deploy_invoke(
                    project,
                    attempt,
                    project,
                    Operation::Export,
                    json!({"deployment":true, "test":true}),
                )
                .await?,
        )?;
        let (commit, request) = match test_installation(export) {
            Ok(install) => install,
            Err(error) => {
                self.stage(project, attempt, "services", "failed").await?;
                return Err(error);
            }
        };
        self.ensure_open()?;
        let id = MachineId::ephemeral();
        let root = self.root(id).await?;
        self.stage(project, attempt, "boot", "running").await?;
        let result = async {
            if invoke(root, id, Operation::BootTest, None).await.is_err() {
                self.stage(project, attempt, "boot", "failed").await?;
                bail!(ProjectError::Unavailable("Could not start the temporary VM."));
            }
            let _registration = capacity::Registration::new(&self.0.registered);
            self.stage(project, attempt, "boot", "succeeded").await?;
            let receipt: Receipt = serde_json::from_slice(
                &self
                    .deploy_invoke(project, attempt, id, Operation::Release, request)
                    .await
                    .context(ProjectError::Conflict(
                        "The offline deployment test failed. Check dependencies, startup and service ports.",
                    ))?,
            )?;
            ensure!(receipt.commit == commit, "Unexpected test commit.");
            Ok(())
        }
        .await;
        // A failed boot can already have a disk or a detached worker. Never
        // let a history write failure skip cleanup or release its slot early.
        let progress = self.stage(project, attempt, "cleanup", "running").await;
        if invoke(root, id, Operation::DiscardTest, None)
            .await
            .is_err()
        {
            self.retry_discard(root.clone(), id, slot);
            bail!(ProjectError::Unavailable(
                "Lumi will retry removing the temporary VM."
            ));
        }
        progress?;
        self.stage(project, attempt, "cleanup", "succeeded").await?;
        result
    }

    fn retry_discard(&self, root: PathBuf, id: MachineId, slot: Option<OwnedSemaphorePermit>) {
        tracing::warn!(%id, "Could not remove temporary VM, retrying");
        let pool = self.clone();
        tokio::spawn(async move {
            let _slot = slot;
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                if pool.ensure_open().is_err()
                    || invoke(&root, id, Operation::DiscardTest, None)
                        .await
                        .is_ok()
                {
                    break;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Brief, Starter};

    #[test]
    fn test_receipts_cannot_supply_bindings_or_select_an_existing_installation() -> Result<()> {
        let commit = "a".repeat(40);
        let draft = |services: Value| {
            Export::parse(&serde_json::to_vec(&json!({
                "commit":commit,"bundle":"files","services":services,
                "network":true,"bindings":["private"],"previous":"live","test":false,
            }))?)
        };
        let (_, input) = test_installation(draft(json!({}))?)?;
        assert_eq!(
            input,
            json!({
                "commit":commit,"bundle":"files","test":true,"deployment":true,"previous":null
            })
        );
        for invalid in [
            Value::Null,
            json!({"exports":{"web":{"port":8080,"protocol":"tcp"}}}),
        ] {
            assert!(test_installation(draft(invalid)?).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn full_host_records_failure_before_building_an_unsaved_draft() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let draft = site.create(Brief {
            title: "Unfinished".into(),
            description: String::new(),
            starter: Starter::Blank,
        })?;
        let pool = Pool::new(site.clone(), Default::default()).with_limit(Some(1))?;
        let occupied = pool.admit().await?;
        let test = pool.test_draft(draft.id).await?;
        assert_eq!(test["kind"], "test");
        assert_eq!(test["status"], "failed");
        assert_eq!(test["availability"], "unchanged");
        assert_eq!(test["error"], ProjectError::Capacity.to_string());
        assert_eq!(test["stages"][0]["stage"], "prepare");
        assert_eq!(test["stages"][0]["status"], "failed");
        assert_eq!(site.read(draft.id)?.unwrap().revision, draft.revision);
        assert_eq!(site.app(draft.id)?.version, 0);
        assert_eq!(site.list()?.len(), 1);
        assert!(site.publication(draft.id)?.is_none());
        assert!(pool.0.root.get().is_none());
        assert_eq!(pool.sample().await.reserved, 1);
        drop(occupied);
        let slot = pool.test_slot()?;
        assert!(pool.admit().await.is_err());
        drop(slot);
        assert!(pool.admit().await.is_ok());
        Ok(())
    }
}
