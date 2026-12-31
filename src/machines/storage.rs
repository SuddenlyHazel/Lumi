//! Load VM records and persist their settings on the host.
//! The pool releases the registry lock before disk or database I/O.
use super::{Pool, Preferences, ProjectError, Unit};
use crate::prelude::*;
use std::{
    fs,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
};
use tracing::Span;

fn pref_path(site: &Workspace, id: MachineId) -> PathBuf {
    site.root().join("lifecycle").join(format!("{id}.json"))
}

fn preferences(site: &Workspace, id: MachineId) -> Result<Option<Preferences>> {
    match fs::read(pref_path(site, id)) {
        Ok(data) => Ok(Some(serde_json::from_slice(&data)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl Pool {
    /// Run synchronous workspace I/O on a blocking worker in the caller's trace span.
    pub(super) async fn storage<T: Send + 'static>(
        &self,
        run: impl FnOnce(&Workspace) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let site = self.0.site.clone();
        let span = Span::current();
        tokio::task::spawn_blocking(move || span.in_scope(|| run(&site))).await?
    }

    /// Atomically replace the VM's settings file after flushing the new contents.
    pub(super) async fn persist(&self, id: MachineId, settings: Preferences) -> Result<()> {
        self.storage(move |site| {
            let path = pref_path(site, id);
            let dir = path.parent().context("Missing lifecycle directory")?;
            fs::create_dir_all(dir)?;
            let file = tempfile::NamedTempFile::new_in(dir)?;
            serde_json::to_writer(&file, &settings)?;
            file.as_file().sync_all()?;
            file.persist(path)?;
            Ok(())
        })
        .await
    }

    /// After a failed fork or first publication, only remove the host files
    /// once the unregistered VM has been discarded.
    pub(super) async fn discard_allocation(&self, id: MachineId) {
        let result = self
            .storage(move |site| {
                site.discard_unregistered_key(id)?;
                let path = pref_path(site, id);
                if path.try_exists()? {
                    fs::remove_file(path)?;
                }
                Ok(())
            })
            .await;
        if result.is_err() {
            tracing::warn!(%id, "Could not clean up unused machine files");
        }
    }

    pub(super) async fn has_preferences(&self, id: MachineId) -> Result<bool> {
        self.storage(move |site| Ok(pref_path(site, id).try_exists()?))
            .await
    }

    /// Find a VM's [`Unit`] by machine ID. The pool can load draft VM records on
    /// demand. It reserves published VM records at startup or during publishing.
    pub(super) async fn unit(&self, id: MachineId) -> Result<Arc<Unit>> {
        self.get_or_load(id, move |site| {
            ensure!(
                site.read(id)?.is_some(),
                ProjectError::NotFound("Project unavailable.")
            );
            Ok(preferences(site, id)?.unwrap_or_default())
        })
        .await
    }

    /// Load settings outside the registry lock. If another caller adds a
    /// record for the same VM in the meantime, reuse its locks and live state.
    async fn get_or_load(
        &self,
        id: MachineId,
        load: impl FnOnce(&Workspace) -> Result<Preferences> + Send + 'static,
    ) -> Result<Arc<Unit>> {
        self.ensure_open()?;
        if let Some(unit) = self.0.units.lock().await.get(&id).cloned() {
            return Ok(unit);
        }
        let prefs = self.storage(load).await?;
        let mut units = self.0.units.lock().await;
        self.ensure_open()?;
        Ok(units
            .entry(id)
            .or_insert_with(|| Unit::new(id, false, prefs))
            .clone())
    }

    pub(super) fn ensure_open(&self) -> Result<()> {
        ensure!(
            !self.0.closing.load(Ordering::SeqCst),
            ProjectError::Unavailable("Lumi is stopping.")
        );
        Ok(())
    }

    /// Rebuild VM records from the workspace and return the IDs of draft
    /// VMs that should start automatically.
    pub(super) async fn load_units(&self) -> Result<Vec<MachineId>> {
        let loaded = self
            .storage(|site| {
                let mut loaded = Vec::new();
                for app in site.published()? {
                    let prefs = preferences(site, app.id)?.unwrap_or_default();
                    loaded.push((app.id, true, prefs));
                }
                for draft in site.list()? {
                    if let Some(prefs) = preferences(site, draft.id)? {
                        loaded.push((draft.id, false, prefs));
                    }
                }
                Ok(loaded)
            })
            .await?;
        let mut start = Vec::new();
        let mut units = self.0.units.lock().await;
        for (id, published, prefs) in loaded {
            if !published && prefs.always {
                start.push(id);
            }
            let unit = units
                .entry(id)
                .or_insert_with(|| Unit::new(id, published, prefs));
            ensure!(
                unit.published == published,
                "App address is already in use."
            );
        }
        Ok(start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Brief, Starter};
    use std::{sync::mpsc, time::Duration};
    use tokio::{sync::oneshot, time::timeout};

    #[tokio::test]
    async fn loading_another_project_does_not_lock_the_registry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let id = site
            .create(Brief {
                title: "Open".into(),
                description: String::new(),
                starter: Starter::Blank,
            })?
            .id;
        let pool = Pool::new(site, Default::default());
        let active = pool.unit(id).await?;
        let other = MachineId::ephemeral();
        let (started, ready) = oneshot::channel();
        let (done, wait) = mpsc::channel();
        let slow = pool.clone();
        let lookup = tokio::spawn(async move {
            slow.get_or_load(other, move |_| {
                let _ = started.send(());
                wait.recv_timeout(Duration::from_secs(5))?;
                Ok(Preferences::default())
            })
            .await
        });
        ready.await?;
        let cached = timeout(Duration::from_secs(1), pool.unit(id)).await??;
        assert!(Arc::ptr_eq(&active, &cached));
        let winner = pool
            .get_or_load(other, |_| Ok(Preferences::default()))
            .await?;
        done.send(())?;
        assert!(Arc::ptr_eq(&winner, &lookup.await??));
        Ok(())
    }
}
