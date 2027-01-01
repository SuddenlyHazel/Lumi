//! Carry a single authorized TCP connection or UDP conversation over Iroh.
//!
//! Both endpoints and both QUIC handles live on this host. Guest bridges see
//! only their local TCP sockets. Pairing authenticates the machine keys before
//! the pool starts a sleeping receiver. A guest session can end independently
//! of its endpoint, so the caller owns the VM leases and cancels stale relays.

use crate::{prelude::*, services::Protocol};
use axum::body::Bytes;
use futures_util::{SinkExt, TryStreamExt};
use iroh::{
    EndpointAddr, NetReportConfig, RelayMode, SecretKey,
    endpoint::{
        BindOpts, Connection, IncomingAddr, PortmapperConfig, QuicTransportConfig,
        SendDatagramError, presets,
    },
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, copy_bidirectional, join},
    net::TcpStream,
    runtime::Handle,
    sync::{Mutex, Notify},
    time::timeout,
};
use tokio_util::codec::{FramedWrite, LengthDelimitedCodec};

const ALPN: &[u8] = b"lumi/network/1";
const HANDSHAKE: Duration = Duration::from_secs(5);
pub(crate) const UDP_IDLE: Duration = Duration::from_secs(15);
/// The bridges use IPv4 loopback. Leave room for the IP and UDP headers.
pub(crate) const MAX_UDP: usize = 65_507;

/// The machine's persistent key and a host-local socket. Keep a handle alive
/// while the machine has active connections, including during a cold boot.
pub(super) struct Endpoint {
    peer: iroh::Endpoint,
    socket: SocketAddr,
    bound_at: Instant,
    pairing: Arc<Mutex<()>>,
    runtime: Handle,
}

impl Endpoint {
    /// Neither discovery nor traffic for Lumi services should leave loopback.
    pub(super) async fn bind(key: SecretKey) -> Result<Self> {
        // The connection can wait through a long VM boot. Iroh's keepalives
        // run during this wait. Bound the amount in flight per conversation.
        let transport = QuicTransportConfig::builder()
            .max_concurrent_bidi_streams(1u32.into())
            .max_concurrent_uni_streams(4u32.into())
            .datagram_send_buffer_size(128 * 1024)
            .datagram_receive_buffer_size(Some(128 * 1024))
            .receive_window((512u32 * 1024).into())
            .send_window(512 * 1024)
            .build();
        let peer = iroh::Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .alpns(vec![ALPN.to_vec()])
            .transport_config(transport)
            .clear_ip_transports()
            .bind_addr_with_opts("127.0.0.1:0", BindOpts::default().set_prefix_len(32))?
            .relay_mode(RelayMode::Disabled)
            .clear_address_lookup()
            .portmapper_config(PortmapperConfig::Disabled)
            .net_report_config(NetReportConfig::minimal())
            .bind()
            .await?;
        let sockets = peer.bound_sockets();
        ensure!(
            matches!(sockets.as_slice(), [addr] if addr.ip() == Ipv4Addr::LOCALHOST),
            "Expected a single loopback network socket"
        );
        Ok(Self {
            peer,
            socket: sockets[0],
            bound_at: Instant::now(),
            pairing: Arc::default(),
            runtime: Handle::current(),
        })
    }

    pub(super) fn id(&self) -> MachineId {
        self.peer.id().into()
    }

    /// The newer endpoint always dials. Iroh sends Initial packets to known
    /// addresses, including a previous socket for the same key. That socket
    /// can refuse a new handshake while draining after suspension. The newer
    /// endpoint only knows the current socket. Either end can open the stream.
    pub(super) async fn pair(&self, destination: &Self) -> Result<(Connection, Connection)> {
        ensure!(
            self.id() != destination.id(),
            "Use localhost for this machine"
        );
        if self.bound_at < destination.bound_at {
            let (receiver, caller) = destination.dial(self).await?;
            Ok((caller, receiver))
        } else {
            self.dial(destination).await
        }
    }

    /// Only one dial can own the destination's next accept. A cancelled
    /// caller leaves that short handshake running under the lock so the
    /// next dial from the same socket cannot inherit its incoming connection.
    async fn dial(&self, destination: &Self) -> Result<(Connection, Connection)> {
        let guard = destination.pairing.clone().lock_owned().await;
        let target = destination.peer.clone();
        let addr = EndpointAddr::new(target.id()).with_ip_addr(destination.socket);
        let caller = self.peer.clone();
        let socket = self.socket;
        tokio::spawn(async move {
            let _guard = guard;
            timeout(HANDSHAKE, async {
                let (outgoing, incoming) = tokio::try_join!(
                    async { Ok::<_, anyhow::Error>(caller.connect(addr, ALPN).await?) },
                    async {
                        loop {
                            let request =
                                target.accept().await.context("Network endpoint closed")?;
                            if matches!(request.remote_addr(), IncomingAddr::Ip(ip) if ip == socket)
                            {
                                break Ok(request.await?);
                            }
                            request.refuse();
                        }
                    }
                )?;
                ensure!(
                    outgoing.remote_id() == target.id() && incoming.remote_id() == caller.id(),
                    "Unexpected network peer"
                );
                Ok((outgoing, incoming))
            })
            .await
            .context("Network handshake timed out")?
        })
        .await?
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let peer = self.peer.clone();
        self.runtime.spawn(async move { peer.close().await });
    }
}

/// Reset incomplete connections on rejection, cancellation or a failed copy.
/// A clean EOF could make a truncated response look successful.
pub(crate) struct RelaySocket {
    pub(super) stream: TcpStream,
    complete: bool,
}

impl RelaySocket {
    pub(crate) fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            complete: false,
        }
    }

    /// A published host port connects directly to the VM's ingress channel.
    pub(crate) async fn forward(mut self, guest: TcpStream) -> Result<()> {
        let mut guest = Self::new(guest);
        self.stream.set_nodelay(true)?;
        copy_bidirectional(&mut self.stream, &mut guest.stream).await?;
        self.complete = true;
        guest.complete = true;
        Ok(())
    }
}

impl Drop for RelaySocket {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.stream.set_zero_linger();
        }
    }
}

/// Forward bytes only after the pool confirms the destination's listener is ready.
pub(super) async fn relay(
    mut source: RelaySocket,
    target: TcpStream,
    pair: (Connection, Connection),
    protocol: Protocol,
) -> Result<()> {
    let mut target = RelaySocket::new(target);
    source.stream.set_nodelay(true)?;
    target.stream.set_nodelay(true)?;
    match protocol {
        Protocol::Tcp => {
            let (caller, receiver) = pair;
            // QUIC exposes a stream to accept_bi only after the first write.
            // Consume a marker here so a server can send the first app byte.
            let (mut tx, rx) = caller.open_bi().await?;
            tx.write_all(&[1]).await?;
            let (reply, mut request) = receiver.accept_bi().await?;
            ensure!(request.read_u8().await? == 1, "Invalid TCP stream");
            let mut client = join(rx, tx);
            let mut server = join(request, reply);
            // Both directions must finish. EOF on one side leaves the other
            // open for a reply to the last byte of an upload.
            tokio::try_join!(
                copy_bidirectional(&mut source.stream, &mut client),
                copy_bidirectional(&mut target.stream, &mut server)
            )?;
        }
        Protocol::Udp => {
            udp(&mut source.stream, &mut target.stream, pair, UDP_IDLE).await?;
        }
    }
    source.complete = true;
    target.complete = true;
    Ok(())
}

/// UDP has no close handshake. Expire both directions together once neither
/// bridge is receiving application datagrams. QUIC keepalives don't count.
async fn udp(
    source: &mut TcpStream,
    target: &mut TcpStream,
    pair: (Connection, Connection),
    idle: Duration,
) -> Result<()> {
    let activity = Notify::new();
    tokio::select! {
        result = udp_bridge(source, &pair.0, &activity) => result,
        result = udp_bridge(target, &pair.1, &activity) => result,
        _ = async { while timeout(idle, activity.notified()).await.is_ok() {} } => Ok(()),
    }
}

/// Keep the length prefix buffered until the payload is complete. Otherwise
/// EOF just after a nonzero length would look like a clean disconnect.
pub(crate) fn udp_frames(
    socket: &mut TcpStream,
) -> (
    impl futures_util::Stream<Item = std::io::Result<Bytes>> + Unpin,
    FramedWrite<tokio::net::tcp::WriteHalf<'_>, LengthDelimitedCodec>,
) {
    let (read, write) = socket.split();
    let mut codec = LengthDelimitedCodec::builder();
    codec.length_field_type::<u16>().max_frame_length(MAX_UDP);
    let writer = codec.new_write(write);
    let reader = codec
        .num_skip(0)
        .length_adjustment(2)
        .new_read(read)
        .map_ok(|frame| frame.freeze().slice(2..));
    (reader, writer)
}

/// Each UDP conversation has its own connection, so the QUIC datagram
/// carries exactly one payload. Only the TCP links need a two-byte length.
async fn udp_bridge(socket: &mut TcpStream, peer: &Connection, activity: &Notify) -> Result<()> {
    let (mut read, mut write) = udp_frames(socket);
    let forward = async {
        while let Some(packet) = read.try_next().await? {
            match peer.send_datagram_wait(packet.clone()).await {
                Ok(()) => (),
                // This packet was never queued. Carry it whole on a stream
                // when it exceeds the current path's datagram limit.
                Err(SendDatagramError::TooLarge) => {
                    let mut stream = peer.open_uni().await?;
                    stream.write_all(&packet).await?;
                    stream.finish()?;
                }
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    };
    let receive = async {
        loop {
            let packet = tokio::select! {
                data = peer.read_datagram() => data?,
                stream = peer.accept_uni() => Bytes::from(stream?.read_to_end(MAX_UDP).await?),
            };
            write.send(packet).await?;
            activity.notify_one();
        }
    };
    tokio::select! {
        result = forward => result,
        result = receive => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tokio::{io::AsyncWriteExt, net::TcpListener, time::sleep};

    async fn machine() -> Result<Endpoint> {
        Endpoint::bind(SecretKey::generate()).await
    }

    async fn sockets() -> Result<(TcpStream, TcpStream)> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let client = TcpStream::connect(listener.local_addr()?).await?;
        Ok((client, listener.accept().await?.0))
    }

    #[tokio::test]
    async fn authenticated_direct_dials_survive_cancellation_and_concurrency() -> Result<()> {
        let (a, b, c) = tokio::try_join!(machine(), machine(), machine())?;
        assert!(a.pair(&a).await.is_err());
        assert!(a.peer.address_lookup()?.is_empty());
        assert!(a.peer.addr().relay_urls().next().is_none());
        assert_eq!(a.socket.ip(), Ipv4Addr::LOCALHOST);
        // Drop the first pair future as soon as it hands off the handshake.
        tokio::select! {
            biased;
            _ = a.pair(&b) => (),
            _ = tokio::task::yield_now() => (),
        }
        let (ab, cb, ba) = tokio::try_join!(a.pair(&b), c.pair(&b), b.pair(&a))?;
        for ((sender, receiver), source, target) in [(ab, &a, &b), (cb, &c, &b), (ba, &b, &a)] {
            assert_eq!(sender.remote_id(), target.peer.id());
            assert_eq!(receiver.remote_id(), source.peer.id());
            sender.send_datagram(b"ping".to_vec().into())?;
            assert_eq!(
                &timeout(HANDSHAKE, receiver.read_datagram()).await??[..],
                b"ping"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn repeated_wakes_reuse_machine_key_with_new_sockets() -> Result<()> {
        let caller = machine().await?;
        let key = SecretKey::generate();
        for _ in 0..4 {
            let receiver = Endpoint::bind(key.clone()).await?;
            let (outbound, inbound) = caller.pair(&receiver).await?;
            assert_eq!(outbound.remote_id(), key.public());
            outbound.send_datagram(b"ping".to_vec().into())?;
            assert_eq!(
                &timeout(HANDSHAKE, inbound.read_datagram()).await??[..],
                b"ping"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn tcp_server_speaks_first_then_replies_after_complete_upload() -> Result<()> {
        let (a, b) = tokio::try_join!(machine(), machine())?;
        let (mut client, left) = sockets().await?;
        let (mut server, right) = sockets().await?;
        let pair = a.pair(&b).await?;
        let body = vec![7; 2 * 1024 * 1024];
        let read = async {
            server.write_all(b"G").await?;
            let mut upload = vec![];
            server.read_to_end(&mut upload).await?;
            assert_eq!(upload, body);
            server.write_all(b"OK").await?;
            server.shutdown().await?;
            Ok::<_, anyhow::Error>(())
        };
        let write = async {
            assert_eq!(client.read_u8().await?, b'G');
            client.write_all(&body).await?;
            client.shutdown().await?;
            let mut reply = vec![];
            client.read_to_end(&mut reply).await?;
            assert_eq!(reply, b"OK");
            Ok(())
        };
        timeout(Duration::from_secs(15), async {
            tokio::try_join!(
                relay(RelaySocket::new(left), right, pair, Protocol::Tcp),
                read,
                write
            )
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn slow_reader_bounds_upload_while_replies_keep_flowing() -> Result<()> {
        // Constrain the outgoing lane before connect so Linux socket auto-tuning
        // cannot absorb the entire test payload on behalf of a stalled reader.
        async fn bounded_sockets() -> Result<(TcpStream, TcpStream)> {
            use tokio::net::TcpSocket;
            let listener = TcpSocket::new_v4()?;
            listener.set_recv_buffer_size(64 * 1024)?;
            listener.bind((Ipv4Addr::LOCALHOST, 0).into())?;
            let listener = listener.listen(1)?;
            let sender = TcpSocket::new_v4()?;
            sender.set_send_buffer_size(64 * 1024)?;
            let sender = sender.connect(listener.local_addr()?).await?;
            Ok((sender, listener.accept().await?.0))
        }

        let (a, b) = tokio::try_join!(machine(), machine())?;
        let (mut client, left) = bounded_sockets().await?;
        let (right, mut server) = bounded_sockets().await?;
        let pair = a.pair(&b).await?;
        let exchange = async move {
            let (mut replies, mut requests) = client.split();
            let payload = vec![7; 2 * 1024 * 1024];
            let mut received = vec![0; payload.len()];
            let upload = requests.write_all(&payload);
            tokio::pin!(upload);

            // Peek without consuming. Let the receiver reply with three times
            // as much data while the full upload remains blocked.
            tokio::select! {
                biased;
                done = &mut upload => panic!("Upload finished with reader paused: {done:?}"),
                result = async {
                    assert_eq!(server.peek(&mut [0]).await?, 1);
                    for _ in 0..3 {
                        tokio::try_join!(server.write_all(&payload), replies.read_exact(&mut received))?;
                        assert_eq!(received, payload);
                    }
                    Ok::<_, std::io::Error>(())
                } => { result?; }
            }
            received.fill(0);
            tokio::try_join!(upload, server.read_exact(&mut received))?;
            assert_eq!(received, payload);
            Ok(())
        };
        timeout(Duration::from_secs(15), async {
            tokio::try_join!(
                relay(RelaySocket::new(left), right, pair, Protocol::Tcp),
                exchange
            )
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_transfer_resets_both_bridges() -> Result<()> {
        let (a, b) = tokio::try_join!(machine(), machine())?;
        let (mut client, left) = sockets().await?;
        let (mut server, right) = sockets().await?;
        let task = tokio::spawn(relay(
            RelaySocket::new(left),
            right,
            a.pair(&b).await?,
            Protocol::Tcp,
        ));
        client.write_all(b"x").await?;
        assert_eq!(timeout(HANDSHAKE, server.read_u8()).await??, b'x');
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        for socket in [&mut server, &mut client] {
            let reset = timeout(HANDSHAKE, socket.read(&mut [0]))
                .await?
                .unwrap_err();
            assert_eq!(reset.kind(), std::io::ErrorKind::ConnectionReset);
        }
        Ok(())
    }

    async fn send(from: &mut TcpStream, to: &mut TcpStream, len: usize) -> Result<()> {
        let data: Vec<_> = (0..len).map(|n| n as u8).collect();
        from.write_u16(len as u16).await?;
        from.write_all(&data).await?;
        assert_eq!(usize::from(to.read_u16().await?), len);
        let mut received = vec![0; len];
        to.read_exact(&mut received).await?;
        assert_eq!(received, data);
        Ok(())
    }

    #[tokio::test]
    async fn udp_keeps_datagram_boundaries_and_detects_disconnect() -> Result<()> {
        let (a, b) = tokio::try_join!(machine(), machine())?;
        let (mut client, left) = sockets().await?;
        let (mut server, right) = sockets().await?;
        let pair = a.pair(&b).await?;
        let sender = pair.0.clone();
        let limit = sender.max_datagram_size().unwrap();
        let task = tokio::spawn(relay(RelaySocket::new(left), right, pair, Protocol::Udp));
        timeout(HANDSHAKE, async {
            for len in [0, 1, limit, limit + 1, MAX_UDP] {
                send(&mut client, &mut server, len).await?;
                send(&mut server, &mut client, len).await?;
            }
            let stats = sender.stats().frame_tx;
            assert!(stats.datagram > 0 && stats.stream > 0);
            client.shutdown().await?;
            task.await?
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn partial_or_oversized_udp_frames_end_the_conversation() -> Result<()> {
        let (a, b) = tokio::try_join!(machine(), machine())?;
        for frame in [&[0u8][..], &[0, 3], &[0, 3, 1], &[0xff, 0xff]] {
            let (mut client, left) = sockets().await?;
            let (_server, right) = sockets().await?;
            let task = relay(
                RelaySocket::new(left),
                right,
                a.pair(&b).await?,
                Protocol::Udp,
            );
            client.write_all(frame).await?;
            client.shutdown().await?;
            assert!(timeout(HANDSHAKE, task).await?.is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn udp_idle_timeout_is_shared_between_directions() -> Result<()> {
        let (a, b) = tokio::try_join!(machine(), machine())?;
        let (mut client, mut left) = sockets().await?;
        let (mut server, mut right) = sockets().await?;
        let pair = a.pair(&b).await?;
        let idle = Duration::from_millis(500);
        let task = tokio::spawn(async move { udp(&mut left, &mut right, pair, idle).await });
        for _ in 0..3 {
            sleep(idle / 2).await;
            send(&mut server, &mut client, 42).await?;
        }
        timeout(idle * 3, task).await???;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "hold a live QUIC connection across a simulated long cold boot"]
    async fn wait_for_cold_boot() -> Result<()> {
        let (a, b) = tokio::try_join!(machine(), machine())?;
        let (caller, service) = a.pair(&b).await?;
        sleep(Duration::from_secs(45)).await;
        caller.send_datagram(b"ready".to_vec().into())?;
        assert_eq!(
            &timeout(HANDSHAKE, service.read_datagram()).await??[..],
            b"ready"
        );
        Ok(())
    }

    // Linux process CPU time includes worker threads. Ignore the process
    // name between parentheses, which can contain whitespace.
    fn cpu_ticks() -> Result<u64> {
        let stat = fs::read_to_string("/proc/self/stat")?;
        let mut fields = stat.rsplit_once(')').unwrap().1.split_whitespace().skip(11);
        Ok(fields.next().unwrap().parse::<u64>()? + fields.next().unwrap().parse::<u64>()?)
    }

    #[tokio::test]
    #[ignore = "run separately with --ignored --nocapture on an idle Linux host"]
    async fn endpoint_costs() -> Result<()> {
        let rate = std::process::Command::new("getconf")
            .arg("CLK_TCK")
            .output()?
            .stdout;
        let hz: f64 = std::str::from_utf8(&rate)?.trim().parse()?;
        let mut endpoints = Vec::new();
        for count in [0, 1, 10, 100] {
            while endpoints.len() < count {
                endpoints.push(machine().await?);
            }
            sleep(Duration::from_secs(1)).await;
            let begin = Instant::now();
            let ticks = cpu_ticks()?;
            sleep(Duration::from_secs(5)).await;
            let cpu = (cpu_ticks()? - ticks) as f64 / hz / begin.elapsed().as_secs_f64();
            let rss = fs::read_to_string("/proc/self/smaps_rollup")?;
            let kib = rss
                .lines()
                .find_map(|line| line.strip_prefix("Rss:"))
                .unwrap()
                .trim();
            let fds = fs::read_dir("/proc/self/fd")?.count();
            eprintln!(
                "{count:>3} endpoints: RSS {kib}, {fds} fds, {:.2}% CPU",
                cpu * 100.
            );
        }
        let caller = &endpoints[0];
        let service = &endpoints[1];
        let mut kept = Vec::new();
        let mut lazy = Vec::new();
        for _ in 0..15 {
            let key = SecretKey::generate();
            let start = Instant::now();
            let direct = caller.pair(service).await?;
            kept.push(start.elapsed());
            drop(direct);
            let start = Instant::now();
            let fresh = Endpoint::bind(key).await?;
            let ephemeral = caller.pair(&fresh).await?;
            lazy.push(start.elapsed());
            drop(ephemeral);
        }
        kept.sort();
        lazy.sort();
        eprintln!(
            "Median of 15 loopback dials. Kept {:?}, bind + dial {:?}",
            kept[7], lazy[7]
        );
        Ok(())
    }
}
