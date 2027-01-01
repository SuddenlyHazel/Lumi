//! Translate service declarations to live guest sockets. The pool owns the
//! permission to wake and the leases. The network owns transport and identity.
use super::*;
use crate::network::{Incoming, Link, Route};
use tokio::time::timeout;

impl Pool {
    /// An ordinary boot uses the accepted declarations for this machine.
    /// New installations stage their selected version in the publication code.
    pub(super) async fn attach(&self, unit: &Unit, route: Route) -> Result<Link> {
        let id = unit.id;
        let config = self.storage(move |site| site.service_config(id)).await?;
        Link::configure(&unit.node, &self.0.site, unit.id, route, config).await
    }

    /// The link cancels pending imports on restart, stop, or config
    /// replacement. A waiting accept must never keep the pool alive.
    pub(super) fn listen(&self, id: MachineId, link: &Link) {
        let weak = Arc::downgrade(&self.0);
        link.listen(move |request| {
            let Some(inner) = weak.upgrade() else { return };
            let opened = Instant::now();
            let pool = Pool(inner);
            let closed = request.end.clone();
            tokio::spawn(async move {
                tokio::select! {
                    biased;
                    _ = closed.cancelled() => (),
                    _ = pool.serve_import(id, request, opened) => (),
                }
            });
        });
    }

    /// Keep service opens behind the same lock as the accepted revision
    /// and its bindings. The guest may need to repair an occupied port, so
    /// a rebind failure must neither roll back a committed save nor abandon
    /// a running VM. A later save retries the configuration.
    pub(crate) async fn save_edit(
        &self,
        edit: &Edit,
        save: impl FnOnce(&Workspace) -> Result<Value> + Send + 'static,
    ) -> Result<Value> {
        let unit = &edit.lease.unit;
        let mut live = unit.state.lock().await;
        let mut response = self.storage(save).await?;
        if self.refresh_services(unit, &mut live).await.is_err() {
            live.revoke();
            unit.network_failure("Check for conflicting ports and restart the app.");
            tracing::warn!(project_id = %unit.id, "Saved project, but could not update network services");
            response["warning"] = json!(
                "Saved the project. Check for conflicting ports and restart the app to reconnect its services."
            );
        }
        Ok(response)
    }

    async fn refresh_services(&self, unit: &Unit, live: &mut Live) -> Result<()> {
        let id = unit.id;
        let config = self.storage(move |site| site.service_config(id)).await?;
        let Some(running) = live.running.as_mut() else {
            return Ok(());
        };
        if running.link.active() && running.link.config == config {
            return Ok(());
        }
        running.link.revoke();
        let route = running.link.route.clone();
        running.link = Link::configure(&unit.node, &self.0.site, id, route, config).await?;
        live.invalidated = Some(Instant::now());
        self.listen(id, &running.link);
        Ok(())
    }

    async fn resolve_import(&self, id: MachineId, request: &Incoming) -> Result<(MachineId, u16)> {
        let alias = request.alias.clone();
        let protocol = request.protocol;
        self.storage(move |site| site.resolve_service(id, &alias, protocol))
            .await
    }

    #[tracing::instrument(name="network.open",skip_all,fields(project_id=%id,protocol=?request.protocol))]
    async fn serve_import(&self, id: MachineId, request: Incoming, opened: Instant) {
        let Ok(source) = self.unit(id).await else {
            return;
        };
        let Ok(_available) = self.0.connections.try_acquire() else {
            source.network_failure("The host is busy.");
            return;
        };
        let Ok(_space) = source.node.capacity.try_acquire() else {
            source.network_failure("Too many connections.");
            return;
        };
        // Never hold a caller's lifecycle lock while waiting for the
        // destination. Two services may call each other at the same time.
        let live = source.state.lock().await;
        if request.end.is_cancelled() {
            return;
        }
        let Ok((_, _source_lease)) = live.pin(&source) else {
            return;
        };
        let Ok((id, port)) = self.resolve_import(id, &request).await else {
            source.network_failure("Service unavailable. Check the import and publication.");
            return;
        };
        drop(live);
        let Ok(target) = self.unit(id).await else {
            source.network_failure("Service unavailable.");
            return;
        };
        let Ok(_capacity) = target.node.capacity.try_acquire() else {
            target.network_failure("Too many connections.");
            return;
        };
        let setup = async {
            let pair = request.dial(&target.node, &self.0.site, id).await?;
            let (_, lease, receiver) = self
                .acquire(target.clone(), Some(opened), "imported service")
                .await?;
            // Publication or a save may have committed while this call
            // waited for the machine. Never redirect a stale request.
            ensure!(
                self.resolve_import(source.id, &request).await? == (id, port),
                "Service changed."
            );
            Ok::<_, anyhow::Error>((pair, lease, receiver))
        };
        let Ok(Ok((pair, _lease, receiver))) = timeout(SERVICE_SETUP_TIMEOUT, setup).await else {
            target.network_failure("The service is stopped or could not start.");
            tracing::warn!(destination=%id,"Service connection unavailable");
            return;
        };
        if request
            .forward(pair, receiver, port, &target.node)
            .await
            .is_err()
        {
            target.network_failure("The service did not respond or the connection closed.");
            tracing::warn!(destination=%id,"Service connection ended early");
        }
    }

    /// Reading the network inspector never refreshes the VM's idle timer.
    pub(crate) async fn inspect_network(&self, owner: String) -> Result<Value> {
        let (operator, requests) = self.requests(owner.clone()).await?;
        let forwards = self.forwards().await?;
        let mut apps = self.storage(move |site| site.network_apps(&owner)).await?;
        let mut stats = tokio::task::JoinSet::new();
        for (index, app) in apps.iter_mut().enumerate() {
            let id = serde_json::from_value::<MachineId>(app["id"].clone())?;
            let project = serde_json::from_value(app["project"].clone())?;
            let exports = serde_json::from_value(app["exports"].clone())?;
            app["listening"] = json!(false);
            let unit = self.0.units.lock().await.get(&id).cloned();
            let live = match &unit {
                Some(unit) if app["active"] == true => Some(unit.state.lock().await),
                _ => None,
            };
            app["forwards"] = forwards.inspect(project, &exports, live.as_ref().map(|l| &l.ports));
            let (state, route) = if app["active"] != true {
                ("unpublished", None)
            } else if let Some(live) = &live {
                app["listening"] = json!(live.ports.listening());
                match &live.running {
                    Some(r) => ("running", Some(r.link.route.clone())),
                    None if live.prefs.wakeable => ("sleeping", None),
                    None => ("stopped", None),
                }
            } else {
                ("stopped", None)
            };
            drop(live);
            app["state"] = json!(state);
            stats.spawn(async move {
                let drops = if let Some(route) = route {
                    Link::drops(route).await
                } else {
                    0
                };
                (index, unit, drops)
            });
        }
        let empty = network::Node::default();
        while let Some(outcome) = stats.join_next().await {
            let (index, unit, drops) = outcome?;
            let node = unit.as_ref().map(|u| &u.node);
            node.unwrap_or(&empty).describe(&mut apps[index], drops);
        }
        let policy = *self.0.port_policy.lock().await;
        Ok(json!({
            "apps": apps,
            "portPolicy": operator.then_some(policy),
            "autoAccept": policy.auto_accept.is_some(),
            "operator": operator,
            "operatorConfigured": !self.0.network_operators.is_empty(),
            "requests": requests
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Brief, Starter};

    #[test]
    fn a_new_boot_cannot_accept_an_open_queued_before_stop() {
        let mut live = Live {
            slot: None,
            prefs: Preferences {
                wakeable: true,
                ..Default::default()
            },
            running: None,
            ports: Default::default(),
            invalidated: None,
        };
        let opened = Instant::now();
        assert!(live.accepts(opened));
        live.disconnect();
        live.prefs.wakeable = false;
        let during_stop = Instant::now();
        assert!(!live.accepts(during_stop));
        live.begin_wake();
        live.prefs.wakeable = true;
        assert!(!live.accepts(opened));
        assert!(!live.accepts(during_stop));
        let fresh = live.invalidated.unwrap() + Duration::from_millis(1);
        assert!(live.accepts(fresh));
        // Resuming a suspended machine leaves legitimate pending opens valid.
        let before = live.invalidated;
        live.begin_wake();
        assert_eq!(live.invalidated, before);
    }

    #[tokio::test]
    async fn an_unavailable_workspace_fails_the_pending_opens_without_losing_permission()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let id = site
            .create(Brief {
                title: "Weather".into(),
                description: String::new(),
                starter: Starter::Blank,
            })?
            .id;
        let pool = Pool::new(site, Default::default());
        let unit = pool.unit(id).await?;
        unit.state.lock().await.prefs.wakeable = true;
        // Force preparation to fail before the guest worker can start.
        dir.close()?;
        let opened = Instant::now();
        assert!(
            pool.acquire(unit.clone(), Some(opened), "imported service")
                .await
                .is_err()
        );
        let failed = unit
            .state
            .lock()
            .await
            .invalidated
            .context("Missing failed boot")?;
        assert!(
            pool.acquire(unit.clone(), Some(opened), "imported service")
                .await
                .is_err()
        );
        let live = unit.state.lock().await;
        assert_eq!(live.invalidated, Some(failed));
        assert!(live.running.is_none());
        assert!(live.prefs.wakeable);
        assert!(!unit.busy());
        Ok(())
    }
}
