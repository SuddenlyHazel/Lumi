//! Manage the lifecycle of Lumi's virtual machines (VMs).
//!
//! The host keeps one [`Unit`] per VM in the workspace's [`Pool`]. A draft
//! and its publication each get their own VM, public key and disk. The
//! [`vm` module](crate::vm) uses SmolVM's term *machine* for the same VM.
//!
//! The app server is a process inside the VM. It can exit while the VM
//! keeps running. For example, if a draft's start command fails, Pi can
//! still run in that VM to repair the code.
//!
//! When a browser opens an app, [`Pool::resolve`] returns the host port
//! forwarded to the app server and a [`Lease`] that keeps the VM awake.
//! [`Pool::edit`] lets Pi edit the draft while the proxy serves requests.
//!
//! # What survives a restart
//!
//! Restarting a VM replaces its [`Running`] handles. The [`Unit`] and its
//! locks stay in memory. Restarting Lumi rebuilds the registry from workspace
//! records and saved [`Preferences`]. These settings also record wake permission.
use crate::prelude::*;
use crate::{
    connections,
    hosting::AgentPrivileges,
    network,
    project_error::ProjectError,
    repository::{self, Query, Reply},
    store::TurnEvidence,
    vm::{self, BootReceipt, Operation},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as SyncMutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, OnceCell, OwnedMutexGuard};
use tracing::{Instrument, Span, field::Empty, info_span};

mod capacity;
mod deployments;
mod ingress;
mod operations;
mod publishing;
mod storage;
mod supervision;
mod testing;
mod traffic;

pub(crate) use supervision::ServiceAction;

pub(crate) use ingress::{Decision, Forwards, PortPolicy};

/// Limit how long a pending host or inter-machine connection can wait
/// for a VM to wake and acquire its service lease.
const SERVICE_SETUP_TIMEOUT: Duration = Duration::from_secs(48);

/// Shared handle to one workspace's VM manager.
///
/// Clones share the registry and network. Call [`Self::launch`] once
/// when the host starts and [`Self::shutdown`] when it exits.
#[derive(Clone)]
pub struct Pool(Arc<Inner>);

/// Workspace-wide resources shared by every [`Pool`].
struct Inner {
    capacity: Option<capacity::Capacity>,
    withheld: Mutex<Option<tokio::sync::OwnedSemaphorePermit>>,
    agent_privileges: AgentPrivileges,
    /// Count registered boots without taking lifecycle locks during a scrape.
    registered: Arc<AtomicUsize>,
    /// Cap concurrent relay work across all machines, including pending wakes.
    connections: Arc<tokio::sync::Semaphore>,
    /// Operator-selected ports for published services. Never supplied by a guest.
    forwards: Forwards,
    /// Stable OIDC user IDs allowed to review port requests on this host.
    network_operators: HashSet<String>,
    port_policy: Mutex<PortPolicy>,
    site: Workspace,
    /// The workspace's `machines/` directory, prepared on first use.
    root: OnceCell<PathBuf>,
    /// VM registry keyed by machine ID. Release this lock before waiting on a VM.
    units: Mutex<HashMap<MachineId, Arc<Unit>>>,
    /// Inactivity before automatic suspension. Zero disables the idle timer.
    idle: Duration,
    /// Prevent new starts while shutdown waits for existing operations to finish.
    closing: AtomicBool,
}

/// Lumi's in-memory record for one VM on the host.
///
/// The pool can create this record before the first boot and keeps it while
/// the VM is suspended or stopped. It passes [`Self::id`] to the VM worker,
/// which looks up the VM in SmolVM. Guest processes can restart independently
/// without changing the record.
///
/// The two locks serve different purposes. A boot holds `state` until the VM
/// is ready or cleanup finishes. An agent turn holds `edit` throughout the
/// turn but releases `state` after startup, so the preview stays accessible.
///
/// When waiting for both locks, acquire `edit` before `state`. Code that
/// already holds `state` can only try to take `edit` without waiting. Otherwise
/// it could deadlock with an editor waiting to stop a failed VM.
struct Unit {
    /// The public key of this VM's host-managed Iroh endpoint. The draft
    /// and its publication each keep their own key across boots and releases.
    id: MachineId,
    /// True for a published VM, even while the publication's link is disabled.
    published: bool,
    /// Serializes startup, shutdown and changes to the current VM.
    state: Arc<Mutex<Live>>,
    /// Serializes edits, restores, forks, publishing and credential changes.
    edit: Arc<Mutex<()>>,
    /// Host-side Iroh endpoint, connection slots and traffic counters.
    node: network::Node,
    /// Number of outstanding [`Lease`]s, including both sides of relays.
    pins: AtomicUsize,
    /// Last activity used by the idle timer. Dropping a lease can update it synchronously.
    used: SyncMutex<Instant>,
}

/// VM settings and suspension state saved in `lifecycle/<id>.json` on the host.
///
/// New draft VMs start on demand with network access enabled. Publishing
/// copies the network setting to the published VM. Each VM has its own idle timer.
#[derive(Serialize, Deserialize, Clone, Copy)]
struct Preferences {
    /// The VM has opened its repository at least once, even if the project
    /// has no saved versions yet. Never replace a missing disk after this.
    initialized: bool,
    /// Start the VM with Lumi and keep it running between visits.
    always: bool,
    /// Allow outbound network access and, for drafts, approved connections.
    /// Private service traffic still works when this is off.
    network: bool,
    /// An incoming service call can wake the VM. Persist this while running
    /// so a host restart preserves availability. Explicit Stop revokes it.
    wakeable: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            initialized: false,
            always: false,
            network: true,
            wakeable: false,
        }
    }
}

/// Host connections and health flag for one boot of a VM.
///
/// The host keeps these handles across app server restarts. Each VM boot
/// gets a fresh flag so a late proxy failure only affects the original boot.
struct Running {
    boot: crate::operations::Boot,
    inspection: Option<(Instant, Value)>,
    /// Keep this boot counted until its handles drop.
    _registration: capacity::Registration,
    /// Host loopback port forwarded to the app server on port 8080 in the VM.
    port: u16,
    /// The current guest bridge and its active service declarations.
    link: network::Link,
    /// A proxy failure requested a health check on the next visit.
    unhealthy: Arc<AtomicBool>,
}

/// Only an explicit stop revokes permission to wake after a host restart.
enum Halt {
    Restart { network: bool },
    Suspend,
    Stop,
    Shutdown,
}

/// Mutable VM state protected by [`Unit::state`], including between boots.
struct Live {
    /// Always-on VMs keep their reservation between boots, even if a
    /// credential change, failed start or aborted edit leaves them offline.
    slot: Option<tokio::sync::OwnedSemaphorePermit>,
    /// Present once Lumi registers the VM. The app server can still be down.
    running: Option<Running>,
    /// Host listeners belong to the publication and survive VM suspension.
    ports: ingress::Ports,
    /// Reject traffic queued before a stop, restart or change of routes.
    invalidated: Option<Instant>,
    /// In-memory copy of the VM's saved settings.
    prefs: Preferences,
}

impl Live {
    fn state(&self, u: &Unit, idle: Duration) -> &'static str {
        if self.running.is_some() {
            if !u.busy() && u.elapsed().as_secs() >= idle.as_secs().clamp(2, 60) {
                "idle"
            } else {
                "active"
            }
        } else if self.prefs.wakeable {
            "suspended"
        } else {
            "stopped"
        }
    }

    /// Call only once the worker has confirmed the guest is no longer running.
    fn release_if_auto(&mut self) {
        if !self.prefs.always {
            self.slot.take();
        }
    }

    /// Drop the local handles. Stopping the VM itself requires a worker command.
    fn disconnect(&mut self) {
        self.running = None;
        self.invalidated = Some(Instant::now());
    }

    /// Invalidate existing transfers before waiting for a slow guest shutdown.
    fn revoke(&mut self) {
        self.invalidated = Some(Instant::now());
        if let Some(running) = &self.running {
            running.link.revoke();
        }
    }

    /// A browser visit can reopen a stopped draft. An earlier dial that
    /// was still authenticating when the visit started must stay rejected.
    fn begin_wake(&mut self) {
        if !self.prefs.wakeable {
            self.invalidated = Some(Instant::now());
        }
    }

    fn accepts(&self, opened: Instant) -> bool {
        self.prefs.wakeable
            && self.invalidated.is_none_or(|time| opened > time)
            && self.running.as_ref().is_none_or(|r| r.link.active())
    }

    /// Capture the port and its lease together while the lifecycle lock is held.
    fn pin(&self, unit: &Arc<Unit>) -> Result<(u16, Lease)> {
        let running = self.running.as_ref().context("Missing running VM")?;
        unit.touch();
        unit.pins.fetch_add(1, Ordering::SeqCst);
        Ok((
            running.port,
            Lease {
                unit: unit.clone(),
                unhealthy: running.unhealthy.clone(),
            },
        ))
    }
}

/// Keeps a VM out of automatic suspension during a proxy connection or edit.
///
/// Hold this through the entire response body or WebSocket session. Dropping
/// it releases one pin. Explicit stop and restart operations can still close
/// a proxied connection.
pub struct Lease {
    unit: Arc<Unit>,
    unhealthy: Arc<AtomicBool>,
}

impl crate::proxy::RuntimeLease for Lease {
    fn mark_unhealthy(&self) {
        self.unhealthy.store(true, Ordering::Release);
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if !self.unhealthy.load(Ordering::Acquire) {
            self.unit.touch();
        }
        self.unit.pins.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Unit {
    fn new(id: MachineId, published: bool, prefs: Preferences) -> Arc<Self> {
        Arc::new(Self {
            id,
            published,
            state: Arc::new(Mutex::new(Live {
                slot: None,
                running: None,
                ports: Default::default(),
                invalidated: None,
                prefs,
            })),
            edit: Arc::new(Mutex::new(())),
            node: network::Node::default(),
            pins: AtomicUsize::new(0),
            used: SyncMutex::new(Instant::now()),
        })
    }

    fn network_failure(&self, message: &'static str) {
        if self.node.failure(message) {
            crate::operations::event(Some(self.id), "network", true, message.into());
        }
    }

    fn touch(&self) {
        *self.used.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    fn elapsed(&self) -> Duration {
        self.used
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .elapsed()
    }

    /// Proxied requests, network traffic and edits prevent idle suspension.
    fn busy(&self) -> bool {
        self.pins.load(Ordering::SeqCst) > 0
    }
}

/// Exclusive access to a draft for an agent turn, restore, fork or publication.
///
/// The edit lock excludes other writers and the [`Lease`] prevents idle
/// suspension. Keep both until the guest and host have finished saving or
/// cleaning up the operation.
pub struct Edit {
    _lock: OwnedMutexGuard<()>,
    lease: Lease,
    root: PathBuf,
    /// Network setting to carry over to a fork or publication.
    pub network: bool,
    privileges: AgentPrivileges,
}

impl Edit {
    pub fn can_install_packages(&self) -> bool {
        self.privileges == AgentPrivileges::Extended && self.network && !self.lease.unit.published
    }

    pub async fn install_packages(&self, packages: vm::Packages) -> Result<(), ProjectError> {
        if !self.can_install_packages() {
            return Err(ProjectError::BadRequest("System packages are disabled."));
        }
        invoke(
            &self.root,
            self.lease.unit.id,
            Operation::InstallPackages,
            Some(json!(packages)),
        )
        .await?;
        Ok(())
    }

    /// Build the host worker command that launches the agent in this draft's VM.
    pub fn command(&self) -> std::process::Command {
        vm::worker(&self.root, self.lease.unit.id, Operation::Agent)
    }

    /// Capture an incremental VM checkpoint before Pi starts changing files.
    /// The commit identifies the saved source version when one exists.
    pub async fn checkpoint(&self, commit: Option<&str>) -> Result<()> {
        let id = self.lease.unit.id;
        let receipt = invoke(
            &self.root,
            id,
            Operation::Checkpoint,
            Some(json!({"commit":commit})),
        )
        .await
        .context("Could not save a checkpoint. Lumi hasn't started editing yet.")?;
        let info: Value = serde_json::from_slice(&receipt)?;
        crate::monitor::checkpoint(&info);
        tracing::info!(project_id = %id,
            bytes = info["sizeBytes"].as_u64(),
            reused_bytes = info["reusedBytes"].as_u64(),
            pause_ms = info["pauseMs"].as_u64(),
            "Created edit checkpoint");
        Ok(())
    }

    /// Try to stop an interrupted VM and drop its handles so the next open
    /// reconciles the guest with the last saved project.
    pub async fn abort(&self) {
        let unit = &self.lease.unit;
        let mut live = unit.state.lock().await;
        live.revoke();
        if invoke(&self.root, unit.id, Operation::Stop, None)
            .await
            .is_err()
        {
            tracing::error!(project_id = %unit.id, "Stopping the interrupted workspace failed");
        } else {
            live.release_if_auto();
        }
        live.disconnect();
    }
}

fn boot_bindings(
    site: &Workspace,
    id: MachineId,
    network: bool,
) -> Result<Vec<connections::Binding>> {
    if network {
        connections::bindings(site, id).context("Could not unlock this app's connections.")
    } else {
        Ok(vec![])
    }
}

/// Holds the edit and lifecycle locks for drafts affected by a credential change.
///
/// Keep this guard until the database write commits or fails. Dropping it
/// allows the next boot to read the committed set of connection grants.
pub struct Disconnected {
    _projects: Vec<(MachineId, OwnedMutexGuard<()>, OwnedMutexGuard<Live>)>,
}

/// Run blocking VM work under its own trace span. The worker can finish
/// after its caller disconnects, so the worker records the outcome.
async fn command<T: Send + 'static>(
    id: MachineId,
    operation: &'static str,
    run: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let span = info_span!(
        "vm.command",
        project_id = %id,
        operation,
        exit_code = Empty,
        io_error = Empty,
        otel.status_code = Empty
    );
    let start = Instant::now();
    tokio::task::spawn_blocking(move || {
        span.in_scope(|| {
            tracing::debug!("VM command started");
            let result = run();
            let duration_ms = start.elapsed().as_millis() as u64;
            match &result {
                Err(error) => {
                    span.record("otel.status_code", "ERROR");
                    if let Some(io) = error.downcast_ref::<std::io::Error>() {
                        span.record("io_error", tracing::field::debug(io.kind()));
                    }
                    tracing::warn!(duration_ms, outcome = "failed", "VM command finished");
                }
                Ok(_) if matches!(operation, "status" | "services" | "inspect" | "logs") => {
                    tracing::debug!(duration_ms, "VM status checked")
                }
                Ok(_) => tracing::info!(duration_ms, outcome = "completed", "VM command finished"),
            }
            result
        })
    })
    .await?
}

/// Run one operation in a Lumi worker process and return its stdout.
async fn invoke(
    root: &Path,
    id: MachineId,
    op: Operation,
    input: Option<Value>,
) -> Result<Vec<u8>> {
    let root = root.to_owned();
    command(id, op.into(), move || vm::call(&root, id, op, input)).await
}

/// Trace a background job independently of HTTP requests and report success
/// to the scheduler, including any recovery triggered by a failed health check.
fn maintain<T>(
    id: MachineId,
    operation: &'static str,
    job: impl Future<Output = Result<T>>,
) -> impl Future<Output = bool> {
    let span = crate::telemetry::correlate(info_span!(
        "vm.maintenance",
        trace_id = Empty,
        project_id = %id,
        operation,
        otel.status_code = Empty
    ));
    // VM startup includes the Iroh handshake. Keep its state out of the
    // long-lived maintenance loop, including between health checks.
    let job = Box::pin(job);
    async move {
        let success = job.await.is_ok();
        if !success {
            Span::current().record("otel.status_code", "ERROR");
            tracing::error!("VM maintenance failed");
        }
        success
    }
    .instrument(span)
}

/// Git acknowledges a restore before Lumi accepts it in SQLite.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Restored {
    ready: bool,
    commit: String,
    base_commit: String,
    services: Value,
}

impl Pool {
    /// Create the workspace manager. [`Self::launch`] loads saved settings
    /// and starts background work.
    pub fn new(site: Workspace, forwards: Forwards) -> Self {
        let seconds = std::env::var("LUMI_IDLE_SECONDS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(900);
        Self(Arc::new(Inner {
            capacity: None,
            withheld: Mutex::default(),
            agent_privileges: AgentPrivileges::default(),
            registered: Arc::default(),
            connections: Arc::new(tokio::sync::Semaphore::new(512)),
            forwards,
            network_operators: ingress::network_operators(),
            port_policy: Mutex::default(),
            site,
            root: OnceCell::new(),
            units: Mutex::new(HashMap::new()),
            idle: Duration::from_secs(seconds),
            closing: AtomicBool::new(false),
        }))
    }

    pub fn with_agent_privileges(mut self, privileges: AgentPrivileges) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("configure before sharing pool")
            .agent_privileges = privileges;
        self
    }

    async fn root(&self, id: MachineId) -> Result<&PathBuf> {
        self.0
            .root
            .get_or_try_init(|| async {
                let dir = self.0.site.root().to_owned();
                command(id, "prepare", move || vm::prepare(&dir)).await
            })
            .await
    }

    /// Register the handles for this boot under the lifecycle lock.
    async fn register(
        &self,
        unit: &Unit,
        live: &mut Live,
        port: u16,
        link: network::Link,
        reason: &'static str,
    ) -> Result<()> {
        let id = unit.id;
        let prefs = Preferences {
            initialized: true,
            wakeable: true,
            ..live.prefs
        };
        self.persist(id, prefs).await?;
        live.prefs = prefs;
        // A staged publication must wait for its SQLite commit.
        if !unit.published {
            self.listen(id, &link);
        }
        live.running = Some(Running {
            boot: crate::operations::Boot::new(id, reason),
            inspection: None,
            _registration: capacity::Registration::new(&self.0.registered),
            port,
            link,
            unhealthy: Arc::default(),
        });
        unit.touch();
        Ok(())
    }

    /// Start or resume the VM if the pool has no registered boot for it.
    ///
    /// With `editing` set, keep the draft VM running even if its app server
    /// fails to start. This lets Pi or a restore repair the startup command.
    async fn wake(
        &self,
        u: &Unit,
        live: &mut Live,
        editing: bool,
        reason: &'static str,
    ) -> Result<()> {
        self.ensure_open()?;
        ensure!(
            !u.published || !editing,
            "Published apps are read-only in the studio."
        );
        if live.running.is_some() {
            return Ok(());
        }
        self.reserve(live).await?;
        self.ensure_open()?;
        live.begin_wake();
        let start = Instant::now();
        let result = self.boot(u, live, editing, reason).await;
        crate::monitor::wake(start.elapsed(), result.is_ok());
        crate::operations::event(
            Some(u.id),
            "lifecycle",
            result.is_err(),
            format!(
                "{} via {reason} ({} ms)",
                if result.is_ok() {
                    "Woke"
                } else {
                    "Wake failed"
                },
                start.elapsed().as_millis()
            ),
        );
        if result.is_err() {
            // A failed prepare never launched a worker. Otherwise confirm
            // that any partially started VM has stopped before admitting more.
            let stopped = match self.0.root.get() {
                None => true,
                Some(root) => invoke(root, u.id, Operation::StopRunning, None)
                    .await
                    .is_ok(),
            };
            if stopped {
                live.release_if_auto();
            }
        }
        result
    }

    async fn boot(
        &self,
        u: &Unit,
        live: &mut Live,
        editing: bool,
        reason: &'static str,
    ) -> Result<()> {
        if u.published {
            return self.wake_release(u, live, reason).await;
        }
        let started = Instant::now();
        tracing::info!(project_id = %u.id, resuming = live.prefs.wakeable, "Waking project VM");
        let root = self.root(u.id).await?;
        let id = u.id;
        let network = live.prefs.network;
        let op = if network {
            Operation::Boot
        } else {
            Operation::Offline
        };
        let start = async {
            let initialized = live.prefs.initialized;
            let (bindings, commit, create) = self
                .storage(move |site| {
                    let app = site.app(id)?;
                    let create = !initialized && app.commit.is_none() && app.history.is_empty();
                    Ok((boot_bindings(site, id, network)?, app.commit, create))
                })
                .await?;
            let request = json!({"bindings":bindings, "create":create});
            let boot: BootReceipt =
                serde_json::from_slice(&invoke(root, id, op, Some(request)).await?)?;
            let link = match self.attach(u, boot.network.clone()).await {
                Ok(link) => link,
                Err(_) if editing => {
                    // The editor must still be able to repair a conflicting import.
                    tracing::warn!(project_id = %id, "Opening workspace without private services");
                    let link = network::Link::configure(
                        &u.node,
                        &self.0.site,
                        id,
                        boot.network,
                        Default::default(),
                    )
                    .await?;
                    link.revoke();
                    link
                }
                Err(error) => return Err(error),
            };
            Self::prepare_worktree(id, root, commit.as_deref(), create).await?;
            if let Err(err) = invoke(root, u.id, Operation::Serve, None).await {
                if !editing {
                    return Err(err);
                }
                tracing::warn!(project_id = %u.id, "Opening workspace to repair the app server");
            }
            self.register(u, live, boot.port, link, reason).await
        }
        .await;
        let duration_ms = started.elapsed().as_millis() as u64;
        if start.is_err() {
            tracing::error!(project_id = %u.id, duration_ms, "Project VM failed to open");
        } else {
            tracing::info!(project_id = %u.id, duration_ms, "Project VM ready");
        }
        start
    }

    /// Reconcile interrupted edits with the accepted Git commit before serving.
    /// A draft without a version uses the guest's initial empty commit.
    async fn prepare_worktree(
        id: MachineId,
        root: &Path,
        commit: Option<&str>,
        create: bool,
    ) -> Result<()> {
        invoke(
            root,
            id,
            Operation::Sync,
            Some(json!({"commit":commit,"create":create})),
        )
        .await?;
        Ok(())
    }

    /// Inspect an immutable commit without waking the VM or resetting its idle timer.
    /// The blocking reader owns the lifecycle lock even if the browser disconnects.
    pub(crate) async fn read_source(&self, id: MachineId, query: Query) -> Result<Reply> {
        let machines = self.0.site.root().join("machines");
        self.with_source(id, move |running| {
            if running {
                repository::running(&machines, id, &query)
            } else {
                repository::sleeping(&machines, id, &query)
            }
        })
        .await
    }

    async fn with_source<T: Send + 'static>(
        &self,
        id: MachineId,
        read: impl FnOnce(bool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let unit = self.unit(id).await?;
        let live = unit.state.clone().lock_owned().await;
        self.ensure_open()?;
        ensure!(
            !unit.published,
            ProjectError::NotFound("Project unavailable.")
        );
        let permit = repository::READERS.acquire().await?;
        command(id, "read-git", move || {
            let _permit = permit;
            read(live.running.is_some())
        })
        .await
    }

    /// Get the port and [`Lease`] for a request to a draft or published app.
    ///
    /// The pool owns any required boot or health check. Closing the browser
    /// cancels the wait while the pool finishes registration or cleanup.
    pub async fn resolve(&self, id: MachineId) -> Result<(u16, Lease)> {
        let unit = self.unit(id).await?;
        let (port, lease, _) = self.acquire(unit, None, "app visit").await?;
        Ok((port, lease))
    }

    /// Hold a single lifecycle lock across the health check and boot. Waiting
    /// for a service and copying bytes happen after this guard has been dropped.
    async fn acquire(
        &self,
        unit: Arc<Unit>,
        service_opened: Option<Instant>,
        reason: &'static str,
    ) -> Result<(u16, Lease, network::Receiver)> {
        let mut live = unit.state.clone().lock_owned().await;
        self.ensure_open()?;
        if let Some(opened) = service_opened {
            ensure!(live.accepts(opened), "Service stopped or changed.");
        }
        let pin = |live: &Live, unit: &Arc<Unit>| {
            let (port, lease) = live.pin(unit)?;
            let receiver = live
                .running
                .as_ref()
                .context("Missing network")?
                .link
                .receiver();
            Ok((port, lease, receiver))
        };
        if live
            .running
            .as_ref()
            .is_some_and(|r| !r.unhealthy.load(Ordering::Acquire))
        {
            return pin(&live, &unit);
        }
        // The pool completes registration even if a caller abandons its wait.
        let pool = self.clone();
        tokio::spawn(
            async move {
                let started = Instant::now();
                let sleeping = live.running.is_none();
                if let Err(error) = pool.check(&unit, &mut live, reason).await {
                    // Other opens waiting on the same failed start must not
                    // each trigger another boot.
                    live.invalidated = Some(Instant::now());
                    return Err(error);
                }
                if let Some(opened) = service_opened {
                    // A failed health check can replace the guest while
                    // the lifecycle lock is held.
                    ensure!(live.accepts(opened), "The service changed during startup.");
                }
                if service_opened.is_some() && sleeping {
                    unit.node.woke(started.elapsed());
                    tracing::info!(project_id=%unit.id, duration_ms=started.elapsed().as_millis() as u64, "Woke VM for network traffic");
                }
                pin(&live, &unit)
            }
            .in_current_span(),
        )
        .await?
    }

    /// Stop the affected draft VMs before changing connection credentials.
    ///
    /// Service traffic can still wake a previously suspended VM. A VM the owner
    /// explicitly stopped stays stopped. Hold the returned [`Disconnected`]
    /// guard through the database write.
    pub async fn disconnect(&self, ids: &[MachineId]) -> Result<Disconnected> {
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        let mut projects = Vec::with_capacity(ids.len());
        for id in ids {
            let u = self.unit(id).await?;
            let edit = u
                .edit
                .clone()
                .try_lock_owned()
                .context(ProjectError::Conflict(
                    "Wait for the current edit or stop it first.",
                ))?;
            let live = u.state.clone().lock_owned().await;
            projects.push((id, edit, live));
        }
        // Acquire locks in ID order, then stop running guests first. A paused
        // VM may need one of their slots to flush its checkpoint.
        projects.sort_unstable_by_key(|(_, _, live)| live.slot.is_none());
        for (id, _, live) in &mut projects {
            // A capped host reconciles detached workers at startup. Without a
            // cap, still check for a survivor before changing credentials.
            if live.slot.is_some()
                || live.running.is_some()
                || live.prefs.wakeable
                || (self.0.capacity.is_none() && self.has_preferences(*id).await?)
            {
                // Keep wake permission unchanged across credential rotation.
                self.stop_guest(*id, live).await?;
                live.release_if_auto();
                self.persist(*id, live.prefs).await?;
            }
        }
        Ok(Disconnected {
            _projects: projects,
        })
    }

    /// Wake the draft VM and reserve the draft for one [`Edit`]. A second
    /// writer gets a short wait for cleanup before receiving a conflict.
    #[tracing::instrument(name = "vm.edit", skip_all, fields(project_id = %id))]
    pub async fn edit(&self, id: MachineId) -> Result<Edit> {
        let unit = self.unit(id).await?;
        // A client can send its next message before cancellation has finished
        // rolling back Git and closing Chromium. Keep edits exclusive throughout.
        let lock = tokio::time::timeout(Duration::from_secs(5), unit.edit.clone().lock_owned())
            .await
            .inspect_err(|_| tracing::warn!("Timed out waiting for project edit lock"))
            .context(ProjectError::Conflict(
                "Lumi is already editing this project.",
            ))?;
        self.open_edit(unit, lock).await
    }

    async fn open_edit(&self, unit: Arc<Unit>, lock: OwnedMutexGuard<()>) -> Result<Edit> {
        let id = unit.id;
        let mut live = unit.state.lock().await;
        self.wake(&unit, &mut live, true, "agent or project edit")
            .await?;
        Ok(Edit {
            _lock: lock,
            lease: live.pin(&unit)?.1,
            root: self.root(id).await?.clone(),
            network: live.prefs.network,
            privileges: self.0.agent_privileges,
        })
    }

    /// Copy the VM under the same exclusive lease as editing. Until the
    /// source revision and owner are rechecked and committed, the new project
    /// has no route, auto-start policy or connection grants.
    #[tracing::instrument(name = "vm.fork", skip_all, fields(project_id = %id))]
    pub async fn fork(&self, id: MachineId, revision: i64, owner: String) -> Result<Value> {
        let owner = self
            .storage(move |site| {
                ensure!(
                    site.owns(id, &owner)?,
                    ProjectError::NotFound("Project unavailable.")
                );
                ensure!(
                    site.app(id)?.version > 0,
                    ProjectError::Conflict("Save a version before making a fork.")
                );
                Ok(owner)
            })
            .await?;
        let edit = self.edit(id).await?;
        ensure!(
            self.storage(move |site| site.read(id))
                .await?
                .is_some_and(|p| p.revision == revision),
            ProjectError::Conflict("Project changed. Reopen it first.")
        );
        let _child_slot = self.admit().await?;
        let dest = self.storage(Workspace::new_machine_id).await?;
        let input = json!({"branch":dest});
        let register = async {
            let receipt = invoke(&edit.root, id, Operation::Fork, Some(input))
                .await
                .context("Could not copy the project. The original is still available.")?;
            #[derive(Deserialize)]
            struct CopyReceipt {
                commit: String,
            }
            crate::monitor::checkpoint(&serde_json::from_slice(&receipt)?);
            let copy: CopyReceipt = serde_json::from_slice(&receipt)?;
            self.persist(
                dest,
                Preferences {
                    initialized: true,
                    network: edit.network,
                    ..Preferences::default()
                },
            )
            .await?;
            self.storage(move |site| site.save_fork(id, revision, &owner, dest, &copy.commit))
                .await
        };
        let project = match register.await {
            Ok(project) => project,
            Err(err) => {
                // Never delete a registered project, even if the database
                // outcome was ambiguous after an I/O error.
                if matches!(self.storage(move |site| site.read(dest)).await, Ok(None)) {
                    let cleanup = invoke(
                        &edit.root,
                        dest,
                        Operation::DiscardFork,
                        Some(json!({"source":id})),
                    )
                    .await;
                    if cleanup.is_ok() {
                        self.discard_allocation(dest).await;
                    } else {
                        tracing::error!(copy_id = %dest, "Could not remove unregistered fork");
                    }
                }
                return Err(
                    err.context("Could not save this fork. Reopen the project and try again.")
                );
            }
        };
        tracing::info!(copy_id = %dest, "Created independent project");
        let summary = self
            .storage(move |site| Ok(site.app(dest)?.summary()))
            .await?;
        Ok(json!({"project":project,"app":summary}))
    }

    /// Restore source code in the existing draft, leaving its app data in place.
    ///
    /// `requested` selects a source version. Passing `None` undoes the last
    /// code change, skipping chat-only turns. `revision` checks that the draft
    /// still matches the one the user saw.
    #[tracing::instrument(name = "vm.restore", skip_all, fields(project_id = %id, version = Empty, otel.status_code = Empty))]
    pub async fn restore(
        &self,
        id: MachineId,
        requested: Option<i64>,
        revision: i64,
    ) -> Result<Value> {
        if requested.is_none() {
            ensure!(
                self.storage(move |site| Ok(site.app(id)?.version)).await? > 1,
                ProjectError::Conflict("There is no earlier version to restore.")
            );
        }
        let edit = self.edit(id).await?;
        let (project, mut app, version, target) = self
            .storage(move |site| {
                let project = site
                    .read(id)?
                    .context(ProjectError::NotFound("Project unavailable."))?;
                ensure!(
                    project.revision == revision,
                    ProjectError::Conflict("Project changed. Reopen it first.")
                );
                // Chat-only turns leave the source version unchanged.
                let app = site.app(id)?;
                let version = requested.unwrap_or(app.version - 1);
                let target = site
                    .version_commit(id, version)?
                    .context(ProjectError::NotFound("Version unavailable."))?;
                Ok((project, app, version, target))
            })
            .await?;
        Span::current().record("version", version);
        let input = json!({"commit":app.commit,"targetCommit":target});
        let result = async {
            let tree: Restored = serde_json::from_slice(
                &invoke(&edit.root, id, Operation::Restore, Some(input)).await?,
            )?;
            app.ready = tree.ready;
            app.commit = Some(tree.commit);
            let evidence = TurnEvidence {
                base_commit: Some(tree.base_commit),
                summary: format!("Restored version {version}"),
                services: crate::services::Config::parse(tree.services).unwrap_or_default(),
                ..Default::default()
            };
            self.save_edit(&edit, move |site| {
                let project = site
                    .save_turn(project, &mut app, evidence)?
                    .context(ProjectError::Conflict("Project changed during restore."))?;
                Ok(json!({"project":project,"app":app.summary()}))
            })
            .await
        }
        .await;
        if result.is_err() {
            Span::current().record("otel.status_code", "ERROR");
            tracing::warn!("Restore failed, stopping project VM for recovery");
            edit.abort().await;
        } else {
            tracing::info!("Restored project version");
        }
        result
    }

    /// A full stop can briefly resume a paused VM. Acquire capacity only if
    /// there is a checkpoint to flush.
    async fn stop_guest(&self, id: MachineId, live: &mut Live) -> Result<()> {
        if self.0.capacity.is_some() && live.slot.is_none() {
            // Wake permission survives a clean shutdown or credential rotation.
            debug_assert!(live.running.is_none());
            let root = self.root(id).await?;
            let paused: bool =
                serde_json::from_slice(&invoke(root, id, Operation::StopRunning, None).await?)?;
            if !paused {
                live.invalidated = Some(Instant::now());
                return Ok(());
            }
            self.reserve(live).await?;
        }
        self.retire_boot(id, live, Operation::Stop).await
    }

    /// End active transfers before asking the worker to retire this boot.
    /// Suspension allows fresh opens to queue behind the worker. A stop
    /// also invalidates dials that are still waiting for the lifecycle lock.
    async fn retire_boot(&self, id: MachineId, live: &mut Live, op: Operation) -> Result<()> {
        let root = self.root(id).await?;
        let attached = live.running.as_ref().is_some_and(|r| r.link.active());
        if let Some(running) = &live.running {
            running.link.revoke();
        }
        let result = invoke(root, id, op, None).await;
        if matches!(op, Operation::Stop | Operation::StopRunning) {
            live.invalidated = Some(Instant::now());
        }
        if let Err(error) = result {
            // A failed worker can leave a healthy VM running. Keep it
            // registered and let the next visit verify its health. Only
            // re-enable routes that were active before this operation.
            if let Some(running) = live.running.as_mut() {
                running.unhealthy.store(true, Ordering::Release);
                if attached {
                    running.link.rearm();
                    self.listen(id, &running.link);
                }
            }
            return Err(error);
        }
        live.running = None;
        Ok(())
    }

    /// Suspension and an orderly host shutdown leave active services reachable.
    /// An explicit Stop must survive a restart and refuse incoming traffic.
    async fn stop(&self, u: &Unit, live: &mut Live, halt: Halt) -> Result<()> {
        match halt {
            Halt::Suspend if live.running.is_some() => {
                self.retire_boot(u.id, live, Operation::Pause).await?;
                crate::monitor::suspended();
            }
            Halt::Suspend if live.slot.is_some() => {
                self.retire_boot(u.id, live, Operation::StopRunning).await?;
            }
            Halt::Suspend => (),
            _ if live.running.is_some() || live.slot.is_some() || live.prefs.wakeable => {
                self.stop_guest(u.id, live).await?;
            }
            _ => (),
        }
        let mut prefs = live.prefs;
        match halt {
            Halt::Stop => {
                prefs.always = false;
                prefs.wakeable = false;
            }
            Halt::Suspend => prefs.always = false,
            Halt::Restart { network } => {
                prefs.network = network;
                prefs.wakeable = false;
            }
            Halt::Shutdown => (),
        }
        // Keep the reservation until the saved always-on setting is cleared.
        if let Err(error) = self.persist(u.id, prefs).await {
            live.release_if_auto();
            return Err(error);
        }
        live.prefs = prefs;
        crate::operations::event(
            Some(u.id),
            "lifecycle",
            false,
            match halt {
                Halt::Stop => "Stopped",
                Halt::Suspend => "Suspended",
                Halt::Restart { .. } => "Restarting",
                Halt::Shutdown => "Host shutdown",
            }
            .into(),
        );
        if !matches!(halt, Halt::Restart { .. }) {
            live.slot.take();
        }
        Ok(())
    }

    async fn set_always(&self, u: &Unit, live: &mut Live, always: bool) -> Result<()> {
        if always {
            self.wake(u, live, false, "always on").await?;
        } else if live.running.is_none() && live.slot.is_some() {
            // A failed boot may have left a detached worker behind.
            self.retire_boot(u.id, live, Operation::StopRunning).await?;
        }
        let prefs = Preferences {
            always,
            ..live.prefs
        };
        self.persist(u.id, prefs).await?;
        live.prefs = prefs;
        if live.running.is_none() {
            live.release_if_auto();
        }
        u.touch();
        Ok(())
    }

    /// Apply a VM action from the studio's **App server** menu.
    ///
    /// `status` reports the pool's view of the VM. It skips the app server
    /// health check and leaves the VM's idle timer unchanged.
    pub async fn control(&self, id: MachineId, action: &str, url: String) -> Result<Value> {
        let u = self.unit(id).await?;
        let mut live = u.state.lock().await;
        match action {
            "status" => (),
            "auto" | "always-on" => {
                self.set_always(&u, &mut live, action == "always-on")
                    .await?;
            }
            "start" => {
                self.check(&u, &mut live, "studio start").await?;
                u.touch();
            }
            "stop" | "suspend" | "restart" | "network-on" | "network-off" => {
                let _exclusive = u.edit.try_lock().context(ProjectError::Conflict(
                    "Wait for the current edit or stop it first.",
                ))?;
                let halt = match action {
                    "suspend" => Halt::Suspend,
                    "stop" => Halt::Stop,
                    "network-on" => Halt::Restart { network: true },
                    "network-off" => Halt::Restart { network: false },
                    _ => Halt::Restart {
                        network: live.prefs.network,
                    },
                };
                self.stop(&u, &mut live, halt).await?;
                if !matches!(action, "stop" | "suspend") {
                    self.wake(&u, &mut live, false, "studio restart").await?;
                }
            }
            _ => bail!(ProjectError::BadRequest("Unknown workspace action.")),
        }
        let state = live.state(&u, self.0.idle);
        if action != "status" {
            // The match above accepts only known actions. Never log a rejected value.
            tracing::info!(project_id = %id, operation = action, state, "VM control applied");
        }
        Ok(
            json!({"state":state,"url":live.running.as_ref().map(|_|url),"alwaysOn":live.prefs.always,
                  "editing":u.edit.try_lock().is_err(),
                  "network":live.prefs.network}),
        )
    }

    /// Check the app server as well as its VM when no lease is active.
    /// A custom server can exit while the VM is still running.
    async fn check(&self, unit: &Unit, live: &mut Live, reason: &'static str) -> Result<()> {
        if let Some(running) = &live.running
            && !unit.busy()
        {
            let root = self.root(unit.id).await?;
            running.unhealthy.store(false, Ordering::Release);
            if invoke(root, unit.id, Operation::Status, None)
                .await
                .is_err()
            {
                tracing::warn!(project_id = %unit.id, "VM health check failed, reopening workspace");
                crate::operations::event(
                    Some(unit.id),
                    "health",
                    true,
                    "VM health check failed".into(),
                );
                live.disconnect();
            }
        }
        self.wake(unit, live, false, reason).await
    }

    /// Restore the registry and schedule startup for always-on VMs.
    ///
    /// Check always-on VMs and suspend idle VMs once their leases end.
    pub async fn launch(&self) -> Result<()> {
        let pool = self.clone();
        // Prune unreferenced checkpoint chunks under the workspace lock.
        self.storage(|site| vm::reap(&site.root().join("machines")))
            .await?;
        // A detached candidate can still be executing unaccepted code.
        // Stop it before any request or automatic wake can reuse its VM.
        for (id, disposable) in self.storage(Workspace::interrupted_targets).await? {
            let root = self.root(id).await?;
            invoke(root, id, Operation::StopRunning, None).await?;
            if disposable {
                invoke(root, id, Operation::DiscardRelease, None).await?;
                self.discard_allocation(id).await;
            }
        }
        self.storage(Workspace::interrupt_deployments).await?;
        let start = self.load_units().await?;
        if self.0.site.root().join("machines/d").is_dir() {
            // Disposable guests must never survive the server that created
            // them, even when there is no VM limit to reconcile.
            let id = MachineId::ephemeral();
            let op = if self.0.capacity.is_some() {
                Operation::Reconcile
            } else {
                Operation::ReconcileTests
            };
            invoke(self.root(id).await?, id, op, None)
                .await
                .context("Could not reconcile surviving VM workers.")?;
        }
        if let Some(capacity) = &self.0.capacity {
            ensure!(
                start.len() <= capacity.limit,
                "{} always-on machines exceed LUMI_MAX_RUNNING_MACHINES={}. Raise the limit or disable always-on before lowering it.",
                start.len(),
                capacity.limit
            );
            for id in &start {
                self.reserve(&mut *self.unit(*id).await?.state.lock().await)
                    .await?;
            }
        }
        self.restore_forwards().await?;
        self.load_port_policy().await?;
        self.process_port_requests().await;
        for id in start {
            let pool = self.clone();
            tokio::spawn(async move {
                maintain(id, "startup", async {
                    let unit = pool.unit(id).await?;
                    let mut live = unit.state.lock().await;
                    // Stop may have cleared always-on since load_units.
                    if live.prefs.always {
                        pool.check(&unit, &mut live, "startup").await?;
                    }
                    Ok(())
                })
                .await;
            });
        }
        tokio::spawn(async move {
            let mut last_check = Instant::now();
            while !pool.0.closing.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_secs(2)).await;
                // Stdio MCP writes to the workspace from another process.
                pool.process_port_requests().await;
                let check = last_check.elapsed() >= Duration::from_mins(1);
                if check {
                    last_check = Instant::now();
                    if pool
                        .storage(Workspace::expire_deployment_output)
                        .await
                        .is_err()
                    {
                        tracing::warn!("Could not expire deployment diagnostics");
                    }
                }
                let units: Vec<_> = pool.0.units.lock().await.values().cloned().collect();
                for u in units {
                    let Ok(mut live) = u.state.try_lock() else {
                        continue;
                    };
                    if live.prefs.always {
                        if check && !u.busy() {
                            maintain(
                                u.id,
                                "health_check",
                                pool.check(&u, &mut live, "maintenance"),
                            )
                            .await;
                        }
                        continue;
                    }
                    if live.running.is_none()
                        || pool.0.idle.is_zero()
                        || u.busy()
                        || u.elapsed() < pool.0.idle
                    {
                        continue;
                    }
                    if !maintain(
                        u.id,
                        "idle_suspend",
                        pool.stop(&u, &mut live, Halt::Suspend),
                    )
                    .await
                    {
                        u.touch();
                    }
                }
            }
        });
        Ok(())
    }

    /// Refuse new starts and stop registered VMs in parallel. Each stop
    /// waits for that unit's edit and lifecycle locks before proceeding.
    pub async fn shutdown(&self) {
        self.0.closing.store(true, Ordering::SeqCst);
        let mut tasks = tokio::task::JoinSet::new();
        for unit in self.0.units.lock().await.values() {
            let u = unit.clone();
            let pool = self.clone();
            tasks.spawn(async move {
                let _edit = u.edit.lock().await;
                let mut live = u.state.lock().await;
                live.ports.close().await;
                if live.running.is_some() || live.slot.is_some() {
                    maintain(u.id, "shutdown", pool.stop(&u, &mut live, Halt::Shutdown)).await;
                }
            });
        }
        while tasks.join_next().await.is_some() {}
    }
}

#[cfg(test)]
mod source_tests {
    use super::*;
    use crate::store::{Brief, Starter};
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn cancelled_reader_keeps_wake_excluded_until_disk_is_closed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let id = site
            .create(Brief {
                title: "Paused".into(),
                description: String::new(),
                starter: Starter::Blank,
            })?
            .id;
        let pool = Pool::new(site, Default::default());
        let unit = pool.unit(id).await?;
        let (started, ready) = oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            pool.with_source(id, move |running| {
                assert!(!running);
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5))?;
                Ok(())
            })
            .await
        });
        ready.await?;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(unit.state.try_lock().is_err());
        release.send(())?;
        let live = tokio::time::timeout(Duration::from_secs(2), unit.state.lock()).await?;
        assert!(live.running.is_none());
        Ok(())
    }
}
