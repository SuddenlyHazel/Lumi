//! Operations observes existing boots. No call to resolve, acquire, touch or prepare.
use super::*;
use crate::services::Config;
use futures_util::{StreamExt, stream};
use rusqlite::params;

#[derive(Deserialize, Serialize)]
struct Process {
    pid: u32,
    name: String,
    rss: u64,
    seconds: u64,
}

#[derive(Deserialize, Serialize)]
struct Inspection {
    memory: u64,
    total: u64,
    disk: u64,
    size: u64,
    processes: Vec<Process>,
    report: Value,
}

fn inspection(data: &[u8]) -> Result<Value> {
    let mut info: Inspection = serde_json::from_slice(data)?;
    ensure!(
        info.processes.len() <= 32
            && info
                .processes
                .iter()
                .all(|p| p.name.len() <= 128 && !p.name.contains(char::is_control)),
        "Invalid process report"
    );
    if !info.report.is_null() {
        info.report = json!(supervision::parse_report(&serde_json::to_vec(
            &info.report
        )?)?);
    }
    Ok(json!(info))
}

const UNAVAILABLE: ProjectError =
    ProjectError::Unavailable("The machine is busy, stopped or has restarted.");

/// Snapshot the boot, then release the lifecycle lock before any worker I/O.
/// Never queue behind a change, pin the guest, or apply a late reply to a new boot.
async fn observe<S, T>(
    state: &Mutex<S>,
    boot: fn(&S) -> Option<uuid::Uuid>,
    read: impl Future<Output = Result<T>>,
) -> Result<(tokio::sync::MutexGuard<'_, S>, T)> {
    let expected = {
        let live = state.try_lock().context(UNAVAILABLE)?;
        boot(&live).context(UNAVAILABLE)?
    };
    let data = tokio::time::timeout(Duration::from_secs(5), read).await??;
    let live = state.try_lock().context(UNAVAILABLE)?;
    ensure!(boot(&live) == Some(expected), UNAVAILABLE);
    Ok((live, data))
}

fn current_boot(live: &Live) -> Option<uuid::Uuid> {
    live.running.as_ref().map(|running| running.boot.id)
}

impl Pool {
    pub(crate) fn operations_config(&self) -> Value {
        let privileges = match self.0.agent_privileges {
            AgentPrivileges::Standard => "Standard",
            AgentPrivileges::Extended => "Extended",
        };
        json!({"version":env!("CARGO_PKG_VERSION"),"agentPrivileges":privileges,
               "idleSeconds":self.0.idle.as_secs(),"vcpus":vm::VCPUS,
               "memory":u64::from(vm::MEMORY_MIB)*1024*1024})
    }

    pub(crate) async fn probe_running(&self) {
        let Some(root) = self.0.root.get() else {
            return;
        };
        let units: Vec<_> = self.0.units.lock().await.values().cloned().collect();
        stream::iter(units)
            .for_each_concurrent(4, |unit| async move {
                let read = async {
                    let bytes = invoke(root, unit.id, Operation::Inspect, None).await?;
                    inspection(&bytes)
                };
                if let Ok((mut live, mut data)) = observe(&unit.state, current_boot, read).await
                    && let Some(running) = live.running.as_mut()
                {
                    data["at"] = json!(crate::operations::now());
                    running.inspection = Some((Instant::now(), data));
                }
            })
            .await;
    }

    pub(crate) async fn guest_logs(&self, id: MachineId) -> Result<Value> {
        let unit = self
            .0
            .units
            .lock()
            .await
            .get(&id)
            .cloned()
            .context(UNAVAILABLE)?;
        let root = self.0.root.get().context(UNAVAILABLE)?;
        let (_, bytes) = observe(
            &unit.state,
            current_boot,
            invoke(root, id, Operation::Logs, None),
        )
        .await?;
        let data: Value = serde_json::from_slice(&bytes)?;
        let mut logs = json!({});
        for key in ["server", "build", "packages"] {
            logs[key] = json!(
                data[key]
                    .as_str()
                    .map(|s| crate::store::deployments::writes::diagnostic(s, 8192).0)
            );
        }
        Ok(logs)
    }

    pub(crate) async fn inventory(&self) -> Result<Vec<Value>> {
        let mut apps = self
            .storage(|site| {
                let db = site.connect()?;
                let mut stmt = db.prepare(
                    "SELECT vm,project,owner,published,title,active,services,
                    (SELECT last_active FROM ops_samples s WHERE s.vm=m.vm AND step=3600
                     ORDER BY at DESC LIMIT 1)
                 FROM network_machines m ORDER BY title,vm",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok(json!({
                        "id":r.get::<_,MachineId>(0)?, "project":r.get::<_,MachineId>(1)?,
                        "owner":r.get::<_,String>(2)?, "published":r.get::<_,bool>(3)?,
                        "title":r.get::<_,Option<String>>(4)?.unwrap_or_default(),
                        "enabled":r.get::<_,bool>(5)?, "services":r.get::<_,Value>(6)?,
                        "lastActive":r.get::<_,Option<i64>>(7)?, "state":"stopped", "forwards":[],
                    }))
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        let forwards = self.forwards().await?;
        let units = self.0.units.lock().await.clone();
        for app in &mut apps {
            let id = serde_json::from_value::<MachineId>(app["id"].clone())?;
            let Some(unit) = units.get(&id) else { continue };
            unit.node.describe(app, 0);
            let Ok(live) = unit.state.try_lock() else {
                app["state"] = json!("busy");
                continue;
            };
            app["state"] = json!(live.state(unit, self.0.idle));
            app["always"] = json!(live.prefs.always);
            app["leases"] = json!(unit.pins.load(Ordering::Relaxed));
            app["editing"] = json!(unit.edit.try_lock().is_err());
            if let Some(running) = &live.running {
                app["boot"] = json!(running.boot.id.to_string());
                app["uptime"] = json!(running.boot.started.elapsed().as_secs());
                app["wakeReason"] = json!(running.boot.reason);
                app["lastActive"] = json!(
                    crate::operations::now()
                        - if unit.busy() {
                            0
                        } else {
                            unit.elapsed().as_secs() as i64
                        }
                );
            }
            if let Some((at, reading)) = live.running.as_ref().and_then(|r| r.inspection.as_ref())
                && at.elapsed() < Duration::from_secs(65)
            {
                app["guest"] = reading.clone();
            }
            if unit.published && app["enabled"] == true {
                let config: Config = serde_json::from_value(app["services"].clone())?;
                app["forwards"] = forwards.inspect(
                    serde_json::from_value(app["project"].clone())?,
                    &config.exports,
                    Some(&live.ports),
                );
            }
        }
        Ok(apps)
    }

    pub(crate) async fn operator_action(
        &self,
        id: MachineId,
        action: &str,
        boot: &str,
    ) -> Result<()> {
        self.ensure_open()?;
        let unit = self
            .0
            .units
            .lock()
            .await
            .get(&id)
            .cloned()
            .context(ProjectError::NotFound("Machine unavailable."))?;
        let busy = ProjectError::Conflict("Machine busy or changed. Refresh and try again.");
        let _edit = unit.edit.try_lock().context(busy)?;
        let mut live = unit.state.try_lock().context(busy)?;
        ensure!(
            live.running
                .as_ref()
                .is_some_and(|r| r.boot.id.to_string() == boot),
            busy
        );
        let active = self
            .storage(move |site| {
                Ok(site.connect()?.query_row(
                    "SELECT EXISTS(SELECT 1 FROM network_machines WHERE vm=?1 AND active)",
                    params![id],
                    |r| r.get::<_, bool>(0),
                )?)
            })
            .await?;
        ensure!(active, busy);
        let halt = match action {
            "suspend" => Halt::Suspend,
            "stop" => Halt::Stop,
            "restart" => Halt::Restart {
                network: live.prefs.network,
            },
            _ => bail!(ProjectError::BadRequest("Unknown operation.")),
        };
        self.stop(&unit, &mut live, halt).await?;
        if action == "restart" {
            self.wake(&unit, &mut live, false, "administrator restart")
                .await?;
        }
        Ok(())
    }

    /// Hold only unused permits. Deployments and automatic wakes share this semaphore.
    pub(crate) async fn set_capacity(&self, limit: usize) -> Result<()> {
        let invalid =
            ProjectError::BadRequest("Choose a positive limit within the configured maximum.");
        let capacity = self.0.capacity.as_ref().context(invalid)?;
        ensure!((1..=capacity.limit).contains(&limit), invalid);
        let target = capacity.limit - limit;
        let mut held = self.0.withheld.lock().await;
        let previous = held.as_ref().map_or(0, |p| p.num_permits());
        if target > previous {
            let extra = capacity
                .slots
                .clone()
                .try_acquire_many_owned(u32::try_from(target - previous).context(invalid)?)
                .context(ProjectError::Conflict(
                    "Those slots are in use. Suspend a machine first.",
                ))?;
            if let Some(current) = held.as_mut() {
                current.merge(extra);
            } else {
                *held = Some(extra);
            }
        } else if let Some(current) = held.as_mut() {
            drop(current.split(previous - target));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn slow_inspection_releases_the_lock_and_discards_a_late_reply() {
        let state = Mutex::new(Some(uuid::Uuid::new_v4()));
        let result = observe(&state, |id| *id, async {
            let mut live = state
                .try_lock()
                .expect("traffic and restarts must be able to proceed");
            *live = Some(uuid::Uuid::new_v4());
            Ok("old boot")
        })
        .await;
        assert!(result.is_err());
        *state.lock().await = None;
        let result: Result<(_, ())> = observe(&state, |id| *id, async {
            panic!("must not inspect a stopped guest")
        })
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn held_capacity_cannot_displace_an_existing_slot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pool =
            Pool::new(Workspace::open(dir.path())?, Default::default()).with_limit(Some(3))?;
        let first = pool.admit().await?;
        let second = pool.admit().await?;
        assert!(pool.set_capacity(0).await.is_err());
        assert!(pool.set_capacity(4).await.is_err());
        assert!(pool.set_capacity(1).await.is_err());
        pool.set_capacity(2).await?;
        let sample = pool.sample().await;
        assert_eq!((sample.maximum, sample.limit, sample.reserved), (3, 2, 2));
        assert!(pool.admit().await.is_err());
        drop(second);
        pool.set_capacity(1).await?;
        assert!(pool.admit().await.is_err());
        pool.set_capacity(3).await?;
        assert!(pool.admit().await.is_ok());
        drop(first);
        assert_eq!(pool.sample().await.limit, 3);
        Ok(())
    }

    #[test]
    fn process_reports_discard_commands_and_unknown_fields() -> Result<()> {
        let mut data = json!({"memory":100,"total":200,"disk":1,"size":10,"report":null,
            "processes":[{"pid":1,"name":"server","rss":123,"seconds":0,"args":"secret"}],"token":"secret"});
        assert!(
            !inspection(&serde_json::to_vec(&data)?)?
                .to_string()
                .contains("secret")
        );
        data["processes"][0]["name"] = json!("bad\nname");
        assert!(inspection(&serde_json::to_vec(&data)?).is_err());
        Ok(())
    }
}
