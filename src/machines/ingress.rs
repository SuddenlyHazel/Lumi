//! Host forwards for selected exports of a published app.
//!
//! A host port belongs to an accepted publication, independent of the current
//! boot. Reserve new sockets before disturbing the previous release. Only start
//! delivery once the release commits, and retire old flows before reusing a port.

use super::*;
use crate::services::{self, Config, Export, Protocol};
use std::{
    collections::BTreeMap,
    io,
    net::{self, SocketAddrV4},
    os::fd::AsFd,
    sync::Weak,
};
use tokio::{
    net::{TcpListener, TcpSocket, TcpStream, UdpSocket},
    sync::{OwnedSemaphorePermit, Semaphore, oneshot},
    task::JoinSet,
    time::{sleep, timeout},
};

mod policy;
mod review;
mod udp;
pub(crate) use policy::PortPolicy;
pub(crate) use review::Decision;
pub(super) use review::network_operators;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Forward {
    /// Draft ID, just like an import. Only its active publication is eligible.
    project: MachineId,
    service: String,
    protocol: Protocol,
    listen: SocketAddrV4,
    /// Studio approvals pin the reviewed guest port. File mappings follow
    /// the named service across port changes, as the operator configured.
    #[serde(skip)]
    guest_port: Option<u16>,
}

type Binding = (Protocol, SocketAddrV4);

fn valid_ip(ip: net::Ipv4Addr) -> bool {
    !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast()
}

fn valid_address(addr: SocketAddrV4) -> bool {
    valid_ip(*addr.ip()) && addr.port() >= 1024
}

/// A snapshot of the operator's file and approved requests. Only the file
/// is cached for the lifetime of the host.
#[derive(Clone, Default)]
pub(crate) struct Forwards {
    entries: BTreeMap<MachineId, Vec<Forward>>,
    // Keep the HTTP and monitoring listeners out of all approval paths,
    // including approvals saved before an operator changed the HTTP port.
    reserved: Vec<u16>,
}

impl Forwards {
    pub(crate) fn load(reserved: Vec<u16>) -> Result<Self> {
        let mut forwards = match std::env::var_os("LUMI_FORWARDS_FILE") {
            None => Self::default(),
            Some(path) => {
                let raw = std::fs::read(path).context("Cannot read LUMI_FORWARDS_FILE.")?;
                Self::parse(&raw).context("Check LUMI_FORWARDS_FILE.")?
            }
        };
        forwards.reserved = reserved;
        for rule in forwards.entries.values().flatten() {
            forwards.check_port(rule.protocol, rule.listen)?;
        }
        Ok(forwards)
    }

    fn is_reserved(&self, protocol: Protocol, address: SocketAddrV4) -> bool {
        protocol == Protocol::Tcp && self.reserved.contains(&address.port())
    }

    fn check_port(&self, protocol: Protocol, address: SocketAddrV4) -> Result<()> {
        ensure!(
            !self.is_reserved(protocol, address),
            ProjectError::Conflict("Lumi uses this TCP port. Choose another host port.")
        );
        Ok(())
    }

    fn parse(raw: &[u8]) -> Result<Self> {
        let mut forwards = Self::default();
        let mut bindings = HashSet::new();
        for entry in serde_json::from_slice::<Vec<Forward>>(raw)? {
            ensure!(services::name(&entry.service), "Invalid service name.");
            ensure!(
                valid_address(entry.listen),
                "Specify one host IPv4 address and an unprivileged port."
            );
            ensure!(
                bindings.insert((entry.protocol, entry.listen)),
                "Duplicate host listener."
            );
            forwards
                .entries
                .entry(entry.project)
                .or_default()
                .push(entry);
        }
        Ok(forwards)
    }

    fn matching<'a>(
        &'a self,
        project: MachineId,
        exports: &'a BTreeMap<String, Export>,
    ) -> impl Iterator<Item = (&'a Forward, u16)> {
        self.entries
            .get(&project)
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let export = exports.get(&entry.service)?;
                (export.protocol == entry.protocol
                    && entry.guest_port.is_none_or(|p| p == export.port))
                .then_some((entry, export.port))
            })
    }

    fn describe(&self, project: MachineId, exports: &BTreeMap<String, Export>) -> Value {
        self.inspect(project, exports, None)
    }

    /// Publish previews show the next bindings. For a running host, report
    /// each listener separately since an operator can add just one at a time.
    pub(super) fn inspect(
        &self,
        project: MachineId,
        exports: &BTreeMap<String, Export>,
        ports: Option<&Ports>,
    ) -> Value {
        Value::Array(
            self.matching(project, exports)
                .map(|(entry, _)| {
                    let mut record = json!(entry);
                    if let Some(ports) = ports {
                        record["listening"] =
                            json!(ports.bound.contains_key(&(entry.protocol, entry.listen)));
                    }
                    record
                })
                .collect(),
        )
    }
}

impl Pool {
    /// Restore only active publications. A busy port must not prevent the
    /// operator from opening the studio to inspect or unpublish the app.
    pub(super) async fn restore_forwards(&self) -> Result<()> {
        let forwards = self.forwards().await?;
        for &project in forwards.entries.keys() {
            let Some((id, config)) = self
                .storage(move |site| {
                    let Some(app) = site.publication(project)?.filter(|p| p.active) else {
                        return Ok(None);
                    };
                    Ok(Some((app.id, site.service_config(app.id)?)))
                })
                .await?
            else {
                continue;
            };
            let unit = self.publication_unit(id).await?;
            let mut live = unit.state.lock().await;
            if let Ok(ports) = live
                .ports
                .reserve(&forwards, project, &config)
                .and_then(Reservation::listen)
            {
                live.ports.replace(ports, self, &unit).await;
            } else {
                unit.network_failure(
                    "Could not reopen the host ports. Check the host settings and publish again.",
                );
            }
        }
        Ok(())
    }

    /// Show the owner what the next publication will open without waking it.
    pub(crate) async fn preview_forwards(
        &self,
        project: MachineId,
        rollback_id: Option<String>,
    ) -> Result<Value> {
        let config = self
            .storage(move |site| match rollback_id {
                Some(id) => {
                    let (version, ..) = site.rollback_release(project, &id)?;
                    site.version_services(project, version)
                }
                None => site.service_config(project),
            })
            .await?;
        Ok(self.forwards().await?.describe(project, &config.exports))
    }
}

#[derive(Clone)]
enum Socket {
    Tcp(Arc<TcpListener>),
    Udp(Arc<UdpSocket>),
}

/// Binding ahead of time catches port conflicts without accepting TCP
/// connections while a release is still being installed.
enum Reserved {
    Tcp(TcpSocket),
    Bound(Socket),
}

impl Reserved {
    fn bind((protocol, addr): Binding) -> io::Result<Self> {
        match protocol {
            Protocol::Tcp => {
                let socket = TcpSocket::new_v4()?;
                socket.set_reuseaddr(true)?;
                socket.bind(addr.into())?;
                Ok(Self::Tcp(socket))
            }
            Protocol::Udp => {
                let socket = net::UdpSocket::bind(addr)?;
                socket.set_nonblocking(true)?;
                Ok(Self::Bound(Socket::Udp(Arc::new(UdpSocket::from_std(
                    socket,
                )?))))
            }
        }
    }
}

impl Socket {
    /// Take a temporary handle for draining the kernel queue at handoff.
    /// Tokio's readiness notification might still be pending at that point.
    fn pending(&self) -> io::Result<Pending> {
        match self {
            Self::Tcp(socket) => Ok(Pending::Tcp(socket.as_fd().try_clone_to_owned()?.into())),
            Self::Udp(socket) => Ok(Pending::Udp(socket.as_fd().try_clone_to_owned()?.into())),
        }
    }
}

enum Pending {
    Tcp(net::TcpListener),
    Udp(net::UdpSocket),
}

impl Pending {
    fn drain(&self) -> io::Result<bool> {
        drain_batch(|| match self {
            Self::Tcp(socket) => socket.accept().map(drop),
            Self::Udp(socket) => socket.recv_from(&mut [0]).map(drop),
        })
    }
}

/// Only WouldBlock proves that the previous release's queue is empty.
/// Bound each pass so a busy sender cannot stall publication or revocation.
fn drain_batch(mut discard: impl FnMut() -> io::Result<()>) -> io::Result<bool> {
    use io::ErrorKind::{ConnectionAborted, Interrupted, WouldBlock};

    for _ in 0..128 {
        if let Err(error) = discard() {
            match error.kind() {
                WouldBlock => return Ok(true),
                Interrupted | ConnectionAborted => continue,
                _ => return Err(error),
            }
        }
    }
    Ok(false)
}

/// Sockets held during installation. Dropping a failed candidate releases new
/// bindings and leaves the previous publication's listeners alone.
pub(super) struct Reservation(Vec<(Binding, u16, Reserved)>);

/// The publication can commit now. Only the lifecycle owner may switch the
/// listeners to these new guest ports after the commit succeeds.
pub(super) struct Ready(Vec<(Binding, u16, Socket, Pending)>);

impl Reservation {
    /// Finish all fallible socket work just before committing the release.
    pub(super) fn listen(self) -> Result<Ready> {
        let mut ready = Vec::new();
        for (key, port, reserved) in self.0 {
            let socket = match reserved {
                Reserved::Tcp(socket) => Socket::Tcp(Arc::new(
                    socket.listen(128).map_err(|e| unavailable(key, e))?,
                )),
                Reserved::Bound(socket) => socket,
            };
            let pending = socket.pending()?;
            ready.push((key, port, socket, pending));
        }
        Ok(Ready(ready))
    }
}

fn unavailable((protocol, address): Binding, error: io::Error) -> ProjectError {
    tracing::warn!(?protocol, %address, kind=?error.kind(), "Could not bind host forward");
    ProjectError::PortUnavailable {
        protocol: match protocol {
            Protocol::Tcp => "TCP",
            Protocol::Udp => "UDP",
        },
        port: address.port(),
    }
}

/// The same socket can remain bound while a new release installs. Its flows
/// and destination port are specific to a single release.
#[derive(Default)]
pub(super) struct Ports {
    bound: HashMap<Binding, Listener>,
    bytes: std::sync::OnceLock<Arc<Semaphore>>,
}

struct Listener {
    socket: Socket,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Ports {
    /// Reserve the complete set or return an error before stopping the old VM.
    pub(super) fn reserve(
        &self,
        forwards: &Forwards,
        project: MachineId,
        config: &Config,
    ) -> Result<Reservation> {
        let mut next = Vec::new();
        for (entry, port) in forwards.matching(project, &config.exports) {
            let key = (entry.protocol, entry.listen);
            let socket = match self.bound.get(&key) {
                Some(current) => Reserved::Bound(current.socket.clone()),
                None => Reserved::bind(key).map_err(|e| unavailable(key, e))?,
            };
            next.push((key, port, socket));
        }
        Ok(Reservation(next))
    }

    pub(super) fn listening(&self) -> bool {
        !self.bound.is_empty()
    }

    async fn remove(&mut self, key: Binding) {
        if let Some(listener) = self.bound.remove(&key) {
            drop(listener.stop);
            let _ = listener.task.await;
        }
    }

    /// Wait for every transfer to release its socket before a port can be reused.
    pub(super) async fn close(&mut self) {
        for (_, listener) in self.bound.drain() {
            drop(listener.stop);
            let _ = listener.task.await;
        }
    }

    pub(super) async fn replace(&mut self, next: Ready, pool: &Pool, unit: &Arc<Unit>) {
        self.close().await;
        self.add(next, pool, unit);
    }

    /// A review can add a single port without interrupting unrelated clients.
    fn add(&mut self, next: Ready, pool: &Pool, unit: &Arc<Unit>) {
        for (key, port, socket, pending) in next.0 {
            let target = Target {
                pool: Arc::downgrade(&pool.0),
                unit: Arc::downgrade(unit),
                protocol: key.0,
                port,
            };
            let (stop, end) = oneshot::channel();
            let bound = socket.clone();
            // Drain synchronously before new clients can see the committed
            // listener. Only a backlog or an error needs an asynchronous retry.
            let mut drained = pending.drain();
            let bytes = self
                .bytes
                .get_or_init(|| Arc::new(Semaphore::new(4 * 1024 * 1024)))
                .clone();
            let task = tokio::spawn(async move {
                let mut flows = JoinSet::new();
                let serve = async {
                    loop {
                        match drained {
                            Ok(true) => break,
                            Ok(false) => tokio::task::yield_now().await,
                            Err(_) => sleep(Duration::from_millis(100)).await,
                        }
                        drained = pending.drain();
                    }
                    drop(pending);
                    match socket {
                        Socket::Tcp(listener) => target.tcp(&listener, &mut flows).await,
                        Socket::Udp(listener) => target.udp(listener, bytes, &mut flows).await,
                    }
                };
                tokio::select! {
                    biased;
                    _ = end => (),
                    _ = serve => (),
                }
                flows.shutdown().await;
            });
            self.bound.insert(
                key,
                Listener {
                    socket: bound,
                    stop,
                    task,
                },
            );
        }
    }
}

/// A listener lives as long as the publication. Its idle task must not
/// keep the pool or its own machine alive.
struct Target {
    pool: Weak<Inner>,
    unit: Weak<Unit>,
    protocol: Protocol,
    port: u16,
}

/// One admitted TCP client or UDP conversation. Its timestamp prevents a
/// request waiting for a wake from crossing a release or stop boundary.
struct Open {
    pool: Pool,
    unit: Arc<Unit>,
    opened: Instant,
    protocol: Protocol,
    port: u16,
    _host: OwnedSemaphorePermit,
    _machine: OwnedSemaphorePermit,
}

impl Target {
    /// Charge both limits before spawning a task, including during a cold boot.
    fn open(&self) -> Option<Open> {
        let pool = Pool(self.pool.upgrade()?);
        let unit = self.unit.upgrade()?;
        let (Ok(host), Ok(machine)) = (
            pool.0.connections.clone().try_acquire_owned(),
            unit.node.capacity.clone().try_acquire_owned(),
        ) else {
            unit.network_failure("Too many connections.");
            return None;
        };
        Some(Open {
            pool,
            unit,
            opened: Instant::now(),
            protocol: self.protocol,
            port: self.port,
            _host: host,
            _machine: machine,
        })
    }

    async fn tcp(&self, listener: &TcpListener, flows: &mut JoinSet<()>) {
        loop {
            let result = tokio::select! {
                biased;
                _ = flows.join_next(), if !flows.is_empty() => continue,
                result = listener.accept() => result,
            };
            let Ok((socket, peer)) = result else {
                sleep(Duration::from_millis(100)).await;
                continue;
            };
            let client = network::RelaySocket::new(socket);
            let Some(open) = self.open() else {
                continue;
            };
            flows.spawn(open.run(peer, async move |guest| client.forward(guest).await));
        }
    }
}

impl Open {
    #[tracing::instrument(name="network.forward",skip_all,fields(app_id=%self.unit.id,protocol=?self.protocol))]
    async fn run(self, peer: net::SocketAddr, relay: impl AsyncFnOnce(TcpStream) -> Result<()>) {
        let acquire =
            self.pool
                .acquire(self.unit.clone(), Some(self.opened), "forwarded connection");
        let Ok(Ok((_, _lease, receiver))) = timeout(SERVICE_SETUP_TIMEOUT, acquire).await else {
            self.unit
                .network_failure("The service is stopped or could not start.");
            return;
        };
        if let Err(message) = receiver
            .forward(self.protocol, self.port, peer, &self.unit.node, relay)
            .await
        {
            self.unit.network_failure(message);
        }
    }
}

#[cfg(test)]
mod tests;
