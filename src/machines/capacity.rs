//! One permit follows a VM from admission through its last worker command.
//! A failed health check drops the connection, never the permit. In particular,
//! shutdown of a paused VM can boot SmolVM briefly to flush the guest disk.
use super::*;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(super) struct Capacity {
    pub limit: usize,
    pub slots: Arc<Semaphore>,
}

impl Capacity {
    pub fn new(limit: usize) -> Result<Self> {
        ensure!(
            (1..=Semaphore::MAX_PERMITS).contains(&limit),
            "LUMI_MAX_RUNNING_MACHINES must be a positive machine count."
        );
        Ok(Self {
            limit,
            slots: Arc::new(Semaphore::new(limit)),
        })
    }

    fn take(&self) -> Option<OwnedSemaphorePermit> {
        self.slots.clone().try_acquire_owned().ok()
    }
}

impl Pool {
    pub fn with_limit(mut self, limit: Option<usize>) -> Result<Self> {
        Arc::get_mut(&mut self.0)
            .expect("configure before sharing pool")
            .capacity = limit.map(Capacity::new).transpose()?;
        Ok(self)
    }

    pub(super) async fn reserve(&self, live: &mut Live) -> Result<()> {
        if live.slot.is_none() {
            live.slot = self.admit().await?;
        }
        Ok(())
    }

    pub(super) async fn admit(&self) -> Result<Option<OwnedSemaphorePermit>> {
        let Some(capacity) = &self.0.capacity else {
            return Ok(None);
        };
        if let Some(permit) = capacity.take() {
            return Ok(Some(permit));
        }
        if !self.0.idle.is_zero() {
            // Take a snapshot before inspecting candidates. The caller usually
            // holds its own VM lock, so never wait on another VM's locks here.
            let mut units: Vec<_> = self.0.units.lock().await.values().cloned().collect();
            units.sort_by_cached_key(|u| *u.used.lock().unwrap_or_else(PoisonError::into_inner));
            let idle = Duration::from_secs(self.0.idle.as_secs().clamp(2, 60));
            for unit in units {
                if let Some(permit) = capacity.take() {
                    return Ok(Some(permit));
                }
                let Ok(_edit) = unit.edit.try_lock() else {
                    continue;
                };
                let Ok(mut live) = unit.state.try_lock() else {
                    continue;
                };
                if live.prefs.always
                    || live.running.is_none()
                    || unit.busy()
                    || unit.elapsed() < idle
                {
                    continue;
                }
                self.retire_boot(unit.id, &mut live, Operation::Pause)
                    .await?;
                // Transfer the permit while both machines are locked so a
                // second wake cannot jump ahead of this one.
                let slot = live.slot.take();
                self.persist(unit.id, live.prefs).await?;
                crate::monitor::suspended();
                return Ok(slot);
            }
        }
        crate::monitor::refused();
        bail!(ProjectError::Capacity)
    }
}

#[derive(Default)]
pub(crate) struct Sample {
    pub limit: usize,
    pub running: usize,
    pub reserved: usize,
    pub busy: usize,
    pub active: usize,
    pub drops: usize,
}

impl Pool {
    pub(crate) async fn sample(&self) -> Sample {
        let mut sample = Sample::default();
        for u in self.0.units.lock().await.values() {
            sample.running += usize::from(u.state.try_lock().is_ok_and(|s| s.running.is_some()));
            sample.busy += usize::from(u.busy());
            sample.active += u.node.active_count();
            sample.drops += u.node.ingress_drops.load(Ordering::Relaxed);
        }
        if let Some(c) = &self.0.capacity {
            sample.limit = c.limit;
            sample.reserved = c.limit - c.slots.available_permits();
        } else {
            sample.reserved = sample.running
        }
        sample
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_starts_obey_the_limit_and_reuse_permits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pool =
            Pool::new(Workspace::open(dir.path())?, Default::default()).with_limit(Some(2))?;
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..12 {
            let pool = pool.clone();
            tasks.spawn(async move { pool.admit().await });
        }
        let mut permits = Vec::new();
        while let Some(result) = tasks.join_next().await {
            match result? {
                Ok(Some(permit)) => permits.push(permit),
                Err(err) => assert!(matches!(err.downcast_ref(), Some(ProjectError::Capacity))),
                _ => panic!("missing reservation"),
            }
        }
        assert_eq!(permits.len(), 2);
        permits.pop();
        let unit = Unit::new(MachineId::ephemeral(), false, Preferences::default());
        let mut live = unit.state.lock().await;
        pool.reserve(&mut live).await?;
        live.disconnect();
        pool.reserve(&mut live).await?;
        assert!(pool.admit().await.is_err());
        live.slot.take();
        assert!(pool.admit().await.is_ok());
        assert!(Capacity::new(0).is_err());
        Ok(())
    }
}
