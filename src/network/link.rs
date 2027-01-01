//! Host side of one boot's network links. Private connections use the guest
//! bridge. For a LAN peer the bridge only confirms service readiness, then
//! the host hands the flow to the detached virtio-net gateway.
use crate::{
    prelude::*,
    services::{Config, Protocol},
};
use smolvm::network::ingress::{Endpoint, PortProtocol};
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{Instant, timeout_at},
};

/// Port and two private greetings for one boot. A socket to a reused host
/// port must never carry application traffic until the guest proves it
/// belongs to the expected boot. Keep the greetings out of logs.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Route {
    pub port: u16,
    pub client: String,
    pub server: String,
    /// Only a publication can receive external traffic. This capability
    /// stays on the host, separate from the guest bridge credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress: Option<Endpoint>,
}

#[derive(Deserialize)]
struct Reply {
    server: String,
    ok: bool,
    alias: Option<String>,
    protocol: Option<Protocol>,
    drops: Option<u64>,
}

impl Route {
    /// Replace all import listeners and aliases, including on resume.
    pub(super) async fn configure(&self, config: &Config) -> Result<()> {
        self.exchange(json!({"op":"configure", "imports":config.imports}), 5)
            .await?;
        Ok(())
    }

    /// Wait for an imported TCP connection or the first UDP datagram. The
    /// host resolves the alias against its own copy of the accepted imports.
    pub(super) async fn accept(&self) -> Result<(String, Protocol, TcpStream)> {
        let (reply, stream) = self.exchange(json!({"op":"accept"}), 5).await?;
        Ok((
            reply.alias.context("Missing import alias.")?,
            reply.protocol.context("Missing import protocol.")?,
            stream,
        ))
    }

    /// The destination bridge waits up to 20 seconds for a local listener.
    /// Keep the socket that succeeded, including any server-first greeting.
    pub(super) async fn connect(&self, protocol: Protocol, port: u16) -> Result<TcpStream> {
        let request = json!({"op":"connect", "protocol":protocol, "port":port});
        Ok(self.exchange(request, 25).await?.1)
    }

    /// Off-link clients need the NIC for a routable return path. Linux
    /// routes 127/8 internally, so bind that exact peer inside the guest.
    pub(super) async fn forward(
        &self,
        protocol: Protocol,
        port: u16,
        peer: SocketAddr,
    ) -> Result<TcpStream, &'static str> {
        let SocketAddr::V4(peer) = peer else {
            return Err("Host forwards require IPv4.");
        };
        if peer.ip().is_loopback() {
            let request = json!({"op":"connect", "protocol":protocol, "port":port,
                                 "peer":[peer.ip(), peer.port()]});
            return self
                .exchange(request, 25)
                .await
                .map(|(_, socket)| socket)
                .map_err(|_| "Could not connect to the local service.");
        }
        let gateway = self.ingress.as_ref().ok_or("No published gateway.")?;
        self.exchange(json!({"op":"ready", "protocol":protocol, "port":port}), 25)
            .await
            .map_err(
                |_| "Service unavailable. Check that it listens on 0.0.0.0 and the exported port.",
            )?;
        let transport = match protocol {
            Protocol::Tcp => PortProtocol::Tcp,
            Protocol::Udp => PortProtocol::Udp,
        };
        gateway
            .connect(transport, port, peer)
            .await
            .map_err(|_| "The VM gateway could not open this connection.")
    }

    /// Datagrams discarded by the current guest bridge since startup.
    pub(super) async fn stats(&self) -> Result<u64> {
        let (reply, _) = self.exchange(json!({"op":"stats"}), 1).await?;
        reply.drops.context("Missing datagram count.")
    }

    async fn exchange(&self, mut request: Value, seconds: u64) -> Result<(Reply, TcpStream)> {
        let budget = Duration::from_secs(seconds);
        let mut deadline = Instant::now() + budget;
        let mut stream = timeout_at(deadline, async {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).await?;
            stream.set_nodelay(true)?;
            request["client"] = json!(self.client);
            let mut line = serde_json::to_vec(&request)?;
            ensure!(line.len() < 128 * 1024, "Bridge request too large.");
            line.push(b'\n');
            stream.write_all(&line).await?;
            Ok::<_, anyhow::Error>(stream)
        })
        .await
        .context("Guest bridge connection timed out.")??;

        if request["op"] == "accept" {
            // The idle wait has no deadline. Once a reply starts, bound
            // the rest of the handshake just like any other operation.
            stream.peek(&mut [0]).await?;
            deadline = Instant::now() + budget;
        }
        let reply = timeout_at(deadline, read_reply(&mut stream))
            .await
            .context("Guest bridge did not answer in time.")??;
        ensure!(reply.server == self.server, "Wrong guest bridge.");
        ensure!(reply.ok, "Guest bridge refused the request.");
        Ok((reply, stream))
    }
}

/// A reply and application data can arrive together. Peek before reading
/// so the returned TCP socket still starts at the first payload byte.
async fn read_reply(stream: &mut TcpStream) -> Result<Reply> {
    let mut line = [0; 1024];
    let mut used = 0;
    while used < line.len() {
        let available = stream.peek(&mut line[used..]).await?;
        ensure!(available > 0, "Guest bridge disconnected.");
        let newline = line[used..used + available]
            .iter()
            .position(|&b| b == b'\n');
        let end = used + newline.map_or(available, |i| i + 1);
        stream.read_exact(&mut line[used..end]).await?;
        if newline.is_some() {
            // Deserialization errors can quote guest input, including greetings.
            return serde_json::from_slice(&line[..end])
                .map_err(|_| anyhow::anyhow!("Invalid guest bridge response."));
        }
        used = end;
    }
    bail!("Guest bridge response too large.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        net::TcpListener,
    };

    async fn fixture() -> Result<(TcpListener, Route)> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let route = Route {
            port: listener.local_addr()?.port(),
            client: "caller".into(),
            server: "receiver".into(),
            ingress: None,
        };
        Ok((listener, route))
    }

    async fn answer(listener: &TcpListener, expected: Value, response: &[u8]) -> Result<()> {
        let (mut socket, _) = listener.accept().await?;
        let mut line = String::new();
        BufReader::new(&mut socket).read_line(&mut line).await?;
        assert_eq!(serde_json::from_str::<Value>(&line)?, expected);
        socket.write_all(response).await?;
        Ok(())
    }

    #[tokio::test]
    async fn rearming_a_link_never_revives_old_connections() -> Result<()> {
        use crate::network::{Link, Node};
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let id = site.new_machine_id()?;
        let node = Node::default();
        let (listener, route) = fixture().await?;
        let (_, mut link) = tokio::try_join!(
            answer(
                &listener,
                json!({"op":"configure","client":"caller","imports":{}}),
                b"{\"server\":\"receiver\",\"ok\":true}\n",
            ),
            Link::configure(&node, &site, id, route, Config::default())
        )?;
        let old = link.receiver();
        link.revoke();
        assert!(old.end.is_cancelled());
        assert!(link.receiver().end.is_cancelled());
        link.rearm();
        let current = link.receiver();
        assert!(!current.end.is_cancelled());
        assert!(old.end.is_cancelled());
        drop(link);
        assert!(current.end.is_cancelled());
        Ok(())
    }

    #[tokio::test]
    async fn remote_clients_cannot_fall_back_to_loopback() -> Result<()> {
        let (listener, route) = fixture().await?;
        let peer = "192.0.2.1:5012".parse()?;
        assert!(route.forward(Protocol::Udp, 9000, peer).await.is_err());
        let local = "127.42.0.2:5012".parse()?;
        tokio::try_join!(
            answer(
                &listener,
                json!({"op":"connect","client":"caller","port":9000,"protocol":"udp","peer":["127.42.0.2",5012]}),
                b"{\"server\":\"receiver\",\"ok\":true}\n"
            ),
            async {
                route
                    .forward(Protocol::Udp, 9000, local)
                    .await
                    .map_err(anyhow::Error::msg)
            }
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn clearing_imports_and_reading_drop_totals_use_independent_sockets() -> Result<()> {
        let (listener, route) = fixture().await?;
        let config = Config::default();
        tokio::try_join!(
            answer(
                &listener,
                json!({"op":"configure","client":"caller","imports":{}}),
                b"{\"server\":\"receiver\",\"ok\":true}\n",
            ),
            route.configure(&config)
        )?;
        let (_, drops) = tokio::try_join!(
            answer(
                &listener,
                json!({"op":"stats","client":"caller"}),
                b"{\"server\":\"receiver\",\"ok\":true,\"drops\":11}\n",
            ),
            route.stats()
        )?;
        assert_eq!(drops, 11);
        Ok(())
    }

    #[tokio::test]
    async fn accept_and_connect_preserve_the_first_bytes() -> Result<()> {
        let (listener, route) = fixture().await?;
        let (_, (alias, protocol, mut socket)) = tokio::try_join!(
            answer(
                &listener,
                json!({"op":"accept", "client":"caller"}),
                b"{\"server\":\"receiver\",\"ok\":true,\"alias\":\"sensor\",\"protocol\":\"udp\"}\n\0\0\0\x01\xff",
            ),
            route.accept()
        )?;
        assert_eq!(alias, "sensor");
        assert_eq!(protocol, Protocol::Udp);
        let mut frames = [0; 5];
        socket.read_exact(&mut frames).await?;
        assert_eq!(frames, [0, 0, 0, 1, 255]);

        let (_, mut socket) = tokio::try_join!(
            answer(
                &listener,
                json!({"op":"connect","client":"caller","protocol":"tcp","port":9000}),
                b"{\"server\":\"receiver\",\"ok\":true}\nhello\n",
            ),
            route.connect(Protocol::Tcp, 9000)
        )?;
        let mut greeting = [0; 6];
        socket.read_exact(&mut greeting).await?;
        assert_eq!(&greeting, b"hello\n");
        Ok(())
    }

    #[tokio::test]
    async fn reject_wrong_boot_malformed_and_oversized_replies_without_echoing_input() -> Result<()>
    {
        let (listener, route) = fixture().await?;
        for response in [
            b"{\"server\":\"other\",\"ok\":true,\"drops\":2}\n".as_slice(),
            b"{\"server\":\"receiver\",\"ok\":false,\"error\":\"private\",\"drops\":2}\n",
            b"{\"server\":\"receiver\",\"ok\":true,\"drops\":\"private\"}\n",
            &[b'x'; 1024],
        ] {
            let (sent, received) = tokio::join!(
                answer(&listener, json!({"op":"stats","client":"caller"}), response),
                route.stats()
            );
            sent?;
            let error = format!("{:#}", received.unwrap_err());
            for value in ["other", "caller", "receiver", "private"] {
                assert!(!error.contains(value));
            }
        }
        Ok(())
    }
}
