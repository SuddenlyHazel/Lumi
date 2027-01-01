//! Direct, host-managed connections between services on two Lumi machines.
//!
//! The pool resolves an import to a machine and an exported port. We use
//! that machine's stored Iroh key to authenticate a connection *before* the
//! pool wakes it. The bridge in each guest handles ordinary loopback sockets.
//! No application data passes through a workspace broker.
//!
//! A sleeping machine keeps its key on disk and releases its Iroh socket.
//! Host ports for published exports belong to the VM pool and remain open.
//! Concurrent callers and the next guest attachment share the endpoint opened by the
//! first caller. Replacing an attachment cancels every stream that used it.

mod link;
mod transport;

use crate::{
    prelude::*,
    services::{Config, Protocol},
};
pub(crate) use link::Route;
use std::{
    sync::{
        Arc, Mutex as SyncMutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    net::TcpStream,
    sync::{Mutex, Semaphore},
    time::sleep,
};
use tokio_util::sync::{CancellationToken, DropGuard};
use transport::Endpoint;
pub(crate) use transport::{MAX_UDP, RelaySocket, UDP_IDLE, udp_frames};

/// One machine's host state. Only live attachments and pending dials keep
/// the endpoint alive. Counters survive suspension until the host exits.
pub(crate) struct Node {
    endpoint: Mutex<Weak<Endpoint>>,
    pub(crate) capacity: Arc<Semaphore>,
    pub(crate) ingress_drops: Arc<AtomicUsize>,
    tcp: AtomicUsize,
    udp: AtomicUsize,
    status: SyncMutex<Status>,
}

#[derive(Default)]
struct Status {
    wake: Option<Duration>,
    error: Option<&'static str>,
}

impl Default for Node {
    fn default() -> Self {
        Self {
            endpoint: Mutex::default(),
            capacity: Arc::new(Semaphore::new(64)),
            ingress_drops: Arc::default(),
            tcp: AtomicUsize::default(),
            udp: AtomicUsize::default(),
            status: SyncMutex::default(),
        }
    }
}

impl Node {
    pub(crate) fn active_count(&self) -> usize {
        self.tcp.load(Ordering::Relaxed) + self.udp.load(Ordering::Relaxed)
    }

    async fn endpoint(&self, site: &Workspace, id: MachineId) -> Result<Arc<Endpoint>> {
        let mut weak = self.endpoint.lock().await;
        if let Some(endpoint) = weak.upgrade() {
            return Ok(endpoint);
        }
        let site = site.clone();
        let key = tokio::task::spawn_blocking(move || site.machine_key(id)).await??;
        let endpoint = Arc::new(Endpoint::bind(key).await?);
        ensure!(endpoint.id() == id, "Wrong network identity");
        *weak = Arc::downgrade(&endpoint);
        Ok(endpoint)
    }

    pub(crate) fn active(&self, protocol: Protocol) -> Active<'_> {
        let counter = match protocol {
            Protocol::Tcp => &self.tcp,
            Protocol::Udp => &self.udp,
        };
        counter.fetch_add(1, Ordering::Relaxed);
        self.clear_error();
        Active(counter)
    }

    // These values are independent observations. If a thread panics,
    // the next connection can still read and update the last sample.
    fn status(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn clear_error(&self) {
        self.status().error = None;
    }

    /// Record each new failure once until the connection recovers.
    pub(crate) fn failure(&self, message: &'static str) -> bool {
        self.status().error.replace(message) != Some(message)
    }

    pub(crate) fn woke(&self, elapsed: Duration) {
        self.status().wake = Some(elapsed);
    }

    pub(crate) fn describe(&self, app: &mut Value, guest_drops: u64) {
        app["tcp"] = json!(self.tcp.load(Ordering::Relaxed));
        app["udp"] = json!(self.udp.load(Ordering::Relaxed));
        // Guest import queues and host forwarding queues are disjoint.
        app["drops"] =
            json!(guest_drops.saturating_add(self.ingress_drops.load(Ordering::Relaxed) as u64));
        let status = self.status();
        app["wakeMs"] = json!(status.wake.map(|d| d.as_millis()));
        app["error"] = json!(status.error);
    }
}

/// Live handles for a single set of accepted routes. Only the lifecycle
/// owner holds the guard, so disconnect also revokes outstanding dials.
pub(crate) struct Link {
    pub(crate) config: Config,
    pub(crate) route: Route,
    endpoint: Arc<Endpoint>,
    lifetime: DropGuard,
}

impl Link {
    /// Configure aliases before launching the app. Start forwarding only
    /// after its boot or publication has been accepted by the pool.
    pub(crate) async fn configure(
        node: &Node,
        site: &Workspace,
        id: MachineId,
        route: Route,
        config: Config,
    ) -> Result<Self> {
        let endpoint = node.endpoint(site, id).await?;
        route.configure(&config).await?;
        Ok(Self {
            config,
            route,
            endpoint,
            lifetime: CancellationToken::new().drop_guard(),
        })
    }

    /// End existing transfers even when the VM must stay registered for
    /// recovery, such as a conflicting port after a saved edit.
    pub(crate) fn revoke(&self) {
        self.lifetime.token().cancel();
    }

    /// A failed shutdown leaves the previous boot registered. Its next
    /// listener needs a new lifetime so revoked transfers stay cancelled.
    pub(crate) fn rearm(&mut self) {
        self.lifetime = CancellationToken::new().drop_guard();
    }

    pub(crate) fn active(&self) -> bool {
        !self.lifetime.token().is_cancelled()
    }

    pub(crate) fn listen(&self, dispatch: impl Fn(Incoming) + Send + 'static) {
        if !self.active() || self.config.imports.is_empty() {
            return;
        }
        let route = self.route.clone();
        let end = self.lifetime.token().clone();
        let source = self.endpoint.clone();
        tokio::spawn(async move {
            let cancelled = end.clone();
            let accept = async move {
                loop {
                    match route.accept().await {
                        Ok((alias, protocol, socket)) => dispatch(Incoming {
                            alias,
                            protocol,
                            socket: RelaySocket::new(socket),
                            source: source.clone(),
                            end: end.clone(),
                        }),
                        Err(_) => sleep(Duration::from_millis(250)).await,
                    }
                }
            };
            tokio::select! {
                biased;
                _ = cancelled.cancelled() => (),
                _ = accept => (),
            }
        });
    }

    pub(crate) fn receiver(&self) -> Receiver {
        Receiver {
            route: self.route.clone(),
            end: self.lifetime.token().clone(),
        }
    }

    pub(crate) async fn drops(route: Route) -> u64 {
        route.stats().await.unwrap_or(0)
    }
}

/// A waiting caller belongs to this attachment, even if its machine resumes
/// with the same key and advertises the same service a moment later.
pub(crate) struct Incoming {
    pub(crate) alias: String,
    pub(crate) protocol: Protocol,
    socket: RelaySocket,
    source: Arc<Endpoint>,
    pub(crate) end: CancellationToken,
}

pub(crate) struct Receiver {
    route: Route,
    end: CancellationToken,
}

impl Receiver {
    /// Host forwards carry the peer observed by our listener. Revoke both
    /// setup and copying as soon as the machine loses this attachment.
    pub(crate) async fn forward(
        self,
        protocol: Protocol,
        port: u16,
        peer: std::net::SocketAddr,
        node: &Node,
        relay: impl AsyncFnOnce(TcpStream) -> Result<()>,
    ) -> Result<(), &'static str> {
        tokio::select! {
            biased;
            _ = self.end.cancelled() => Ok(()),
            result = async {
                let remote = self.route.forward(protocol, port, peer).await?;
                let _active = node.active(protocol);
                relay(remote).await.map_err(|_| "The service connection was interrupted.")
            } => result,
        }
    }
}

/// Both authenticated sides of one live connection, held across a shared wake.
pub(crate) struct Dial {
    _endpoint: Arc<Endpoint>,
    pair: (iroh::endpoint::Connection, iroh::endpoint::Connection),
}

impl Incoming {
    pub(crate) async fn dial(&self, node: &Node, site: &Workspace, id: MachineId) -> Result<Dial> {
        let endpoint = node.endpoint(site, id).await?;
        let pair = self.source.pair(&endpoint).await?;
        Ok(Dial {
            _endpoint: endpoint,
            pair,
        })
    }

    pub(crate) async fn forward(
        self,
        dial: Dial,
        receiver: Receiver,
        port: u16,
        node: &Node,
    ) -> Result<()> {
        tokio::select! {
            biased;
            _ = receiver.end.cancelled() => Ok(()),
            result = self.transfer(dial, receiver.route, port, node) => result,
        }
    }

    async fn transfer(mut self, dial: Dial, route: Route, port: u16, node: &Node) -> Result<()> {
        let remote = route.connect(self.protocol, port).await?;
        if self.protocol == Protocol::Udp {
            // Release the queued first reading only once the export has bound.
            self.socket.stream.write_all(&[1]).await?;
        }
        let _active = node.active(self.protocol);
        transport::relay(self.socket, remote, dial.pair, self.protocol).await
    }
}

pub(crate) struct Active<'a>(&'a AtomicUsize);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
