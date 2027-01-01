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

    /// Prefer the oldest idle guest. A worker that fails to pause still owns
    /// its permit, but it must not block admission through a different guest.
    async fn reclaim<'a, F>(
        &self,
        units: &'a mut [Arc<Unit>],
        suspend: impl Fn(&'a Unit) -> F,
    ) -> Option<OwnedSemaphorePermit>
    where
        F: Future<Output = Result<Option<OwnedSemaphorePermit>>>,
    {
        units.sort_by_cached_key(|u| *u.used.lock().unwrap_or_else(PoisonError::into_inner));
        for unit in units {
            if let Some(permit) = self.take() {
                return Some(permit);
            }
            match suspend(unit).await {
                Ok(Some(permit)) => return Some(permit),
                Ok(None) => continue,
                Err(_) => {
                    // Back off just as the periodic idle sweep does.
                    unit.touch();
                    tracing::warn!(project_id = %unit.id, "Could not suspend idle VM for capacity");
                }
            }
        }
        self.take()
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
            let mut units: Vec<_> = self.0.units.lock().await.values().cloned().collect();
            let idle = Duration::from_secs(self.0.idle.as_secs().clamp(2, 60));
            if let Some(slot) = capacity
                .reclaim(&mut units, |unit| self.suspend_idle(unit, idle))
                .await
            {
                return Ok(Some(slot));
            }
        }
        crate::monitor::refused();
        crate::operations::event(None, "capacity", true, "No VM slots available".into());
        bail!(ProjectError::Capacity)
    }

    async fn suspend_idle(
        &self,
        unit: &Unit,
        idle: Duration,
    ) -> Result<Option<OwnedSemaphorePermit>> {
        // The caller usually holds its own VM lock. Never wait on another VM's locks.
        let Ok(_edit) = unit.edit.try_lock() else {
            return Ok(None);
        };
        let Ok(mut live) = unit.state.try_lock() else {
            return Ok(None);
        };
        if live.prefs.always || live.running.is_none() || unit.busy() || unit.elapsed() < idle {
            return Ok(None);
        }
        self.retire_boot(unit.id, &mut live, Operation::Pause)
            .await?;
        // Transfer the permit directly so another wake cannot jump the queue.
        let slot = live.slot.take();
        self.persist(unit.id, live.prefs).await?;
        crate::monitor::suspended();
        crate::operations::event(
            Some(unit.id),
            "lifecycle",
            false,
            "Suspended to free capacity".into(),
        );
        Ok(slot)
    }
}

/// Count the lifetime of each [`Running`] independently of its VM's lock.
/// History reads and edits can hold that lock while the guest serves traffic.
pub(super) struct Registration(Arc<AtomicUsize>);

impl Registration {
    pub(super) fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count.clone())
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(crate) struct Sample {
    pub maximum: usize,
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
            sample.busy += usize::from(u.busy());
            sample.active += u.node.active_count();
            sample.drops += u.node.ingress_drops.load(Ordering::Relaxed);
        }
        sample.running = self.0.registered.load(Ordering::Relaxed);
        if let Some(c) = &self.0.capacity {
            let held = self.0.withheld.lock().await;
            sample.maximum = c.limit;
            sample.limit = c.limit - held.as_ref().map_or(0, |p| p.num_permits());
            sample.reserved = sample.limit - c.slots.available_permits();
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
    async fn failed_pause_keeps_its_permit_and_tries_the_next_guest() -> Result<()> {
        let capacity = Capacity::new(2)?;
        let oldest = Unit::new(MachineId::ephemeral(), false, Preferences::default());
        let next = Unit::new(MachineId::ephemeral(), false, Preferences::default());
        *oldest.used.lock().unwrap() = Instant::now() - Duration::from_secs(90);
        oldest.state.lock().await.slot = capacity.take();
        next.state.lock().await.slot = capacity.take();
        let before = Instant::now();
        let reclaimed = capacity
            .reclaim(&mut [next.clone(), oldest.clone()], |unit| async {
                if unit.id == oldest.id {
                    bail!("simulated pause failure");
                }
                Ok(unit.state.lock().await.slot.take())
            })
            .await;
        assert!(reclaimed.is_some());
        assert!(*oldest.used.lock().unwrap() >= before);
        assert!(oldest.state.lock().await.slot.is_some());
        assert!(next.state.lock().await.slot.is_none());
        assert!(capacity.take().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn sampling_counts_registered_guests_while_the_lifecycle_lock_is_held() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pool =
            Pool::new(Workspace::open(dir.path())?, Default::default()).with_limit(Some(2))?;
        let unit = pool.publication_unit(MachineId::ephemeral()).await?;
        let mut live = unit.state.lock().await;
        pool.reserve(&mut live).await?;

        // A boot reserves capacity before it registers. During a restart the
        // old registration ends while the same slot remains occupied.
        tokio::time::timeout(Duration::from_secs(1), async {
            assert_eq!(pool.sample().await.running, 0);
            let registration = Registration::new(&pool.0.registered);
            let sample = pool.sample().await;
            assert_eq!((sample.running, sample.reserved), (1, 1));
            drop(registration);
            let sample = pool.sample().await;
            assert_eq!((sample.running, sample.reserved), (0, 1));
        })
        .await?;
        Ok(())
    }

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
