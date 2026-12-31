//! A UDP peer is the sender's IP and port on this particular listener. Each
//! peer gets a queue while the VM wakes and a dedicated reply path once ready.
use super::*;
use crate::network::{MAX_UDP, UDP_IDLE};
use std::net::SocketAddr;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Notify, mpsc, mpsc::error::TrySendError},
};

/// Count packets that never left the host queue, including those left
/// in a queue after a failed wake or a change of publication.
struct Packet {
    data: Box<[u8]>,
    _bytes: OwnedSemaphorePermit,
    dropped: Option<Arc<AtomicUsize>>,
}

impl Packet {
    /// Return the wake packet if the peer needs a new conversation. A peer
    /// can expire during dispatch, so use the send result to decide.
    fn enqueue(self, queue: Option<&mpsc::Sender<Self>>) -> Option<Self> {
        let Some(queue) = queue else {
            return Some(self);
        };
        match queue.try_send(self) {
            // A full queue keeps its oldest packets, including the wake packet.
            Ok(()) | Err(TrySendError::Full(_)) => None,
            Err(TrySendError::Closed(packet)) => Some(packet),
        }
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        if let Some(counter) = &self.dropped {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Target {
    pub(super) async fn udp(
        &self,
        socket: Arc<UdpSocket>,
        budget: Arc<Semaphore>,
        flows: &mut JoinSet<()>,
    ) {
        let Some(unit) = self.unit.upgrade() else {
            return;
        };
        let drops = unit.node.ingress_drops.clone();
        drop(unit);
        let mut peers = HashMap::<SocketAddr, mpsc::Sender<Packet>>::new();
        let mut buffer = vec![0; MAX_UDP];
        loop {
            let result = tokio::select! {
                biased;
                _ = flows.join_next(), if !flows.is_empty() => {
                    peers.retain(|_, queue| !queue.is_closed());
                    continue;
                }
                result = socket.recv_from(&mut buffer) => result,
            };
            let Ok((len, peer)) = result else {
                sleep(Duration::from_millis(100)).await;
                continue;
            };
            let Ok(bytes) = budget.clone().try_acquire_many_owned(len as u32) else {
                drops.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            let packet = Packet {
                data: buffer[..len].into(),
                _bytes: bytes,
                dropped: Some(drops.clone()),
            };
            let Some(packet) = packet.enqueue(peers.get(&peer)) else {
                continue;
            };
            let Some(open) = self.open() else { continue };
            let (queue, packets) = mpsc::channel(32);
            let _ = queue.try_send(packet);
            peers.insert(peer, queue);
            let replies = socket.clone();
            flows.spawn(open.run(peer, async move |guest| {
                relay(guest, packets, replies, peer).await
            }));
        }
    }
}

async fn relay(
    mut guest: TcpStream,
    mut packets: mpsc::Receiver<Packet>,
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
) -> Result<()> {
    let activity = Notify::new();
    let (mut reader, mut writer) = guest.split();
    // Keep the two loops independent. Receiving another datagram must never
    // cancel a partial read of the length or payload of an earlier reply.
    let send = async {
        while let Some(mut packet) = packets.recv().await {
            writer.write_u16(packet.data.len() as u16).await?;
            writer.write_all(&packet.data).await?;
            packet.dropped = None;
            activity.notify_one();
        }
        Ok(())
    };
    let receive = async {
        let mut buffer = vec![0; MAX_UDP];
        loop {
            let len = reader.read_u16().await? as usize;
            ensure!(len <= MAX_UDP, "Oversized UDP reply.");
            reader.read_exact(&mut buffer[..len]).await?;
            socket.send_to(&buffer[..len], peer).await?;
            activity.notify_one();
        }
    };
    tokio::select! {
        result = send => result,
        result = receive => result,
        _ = async { while timeout(UDP_IDLE, activity.notified()).await.is_ok() {} } => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_queue_drops_newest_but_expired_peer_returns_the_wake_packet() {
        let drops = Arc::new(AtomicUsize::new(0));
        let budget = Arc::new(Semaphore::new(2));
        let packet = |byte: u8| Packet {
            data: Box::new([byte]),
            _bytes: budget.clone().try_acquire_owned().unwrap(),
            dropped: Some(drops.clone()),
        };
        let (queue, mut packets) = mpsc::channel(1);
        assert!(packet(1).enqueue(Some(&queue)).is_none());
        assert!(packet(2).enqueue(Some(&queue)).is_none());
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        let mut first = packets.try_recv().unwrap();
        assert_eq!(&*first.data, &[1]);
        first.dropped = None;
        drop(first);

        drop(packets);
        let wake = packet(3).enqueue(Some(&queue)).unwrap();
        assert_eq!(&*wake.data, &[3]);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(budget.available_permits(), 1);
    }
}
