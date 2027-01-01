use super::*;

fn mapping(project: MachineId, listen: &str, protocol: Protocol) -> Value {
    json!({"project": project,"listen": listen,"protocol":protocol,"service":"music"})
}

#[test]
fn handoff_requires_an_empty_kernel_queue() -> Result<()> {
    use io::ErrorKind::{ConnectionAborted, Interrupted, WouldBlock};

    let mut pending = [
        Err(Interrupted.into()),
        Err(ConnectionAborted.into()),
        Ok(()),
        Err(WouldBlock.into()),
    ]
    .into_iter();
    assert!(drain_batch(|| pending.next().unwrap())?);
    assert_eq!(pending.len(), 0);
    assert!(!drain_batch(|| Ok(()))?);
    assert!(drain_batch(|| Err(io::Error::other("no file descriptors"))).is_err());
    Ok(())
}

#[test]
fn host_settings_require_an_exact_service_protocol_and_host_socket() -> Result<()> {
    let id = MachineId::ephemeral();
    let address = "127.42.0.2:9000";
    let udp = mapping(id, address, Protocol::Udp);
    let tcp = mapping(id, address, Protocol::Tcp);
    let parse = |input: Value| Forwards::parse(input.to_string().as_bytes());
    let forwards = parse(json!([tcp, udp]))?;
    let config = Config::parse(json!({"exports":{"music":{"protocol":"udp","port":9001}}}))?;
    assert_eq!(forwards.describe(id, &config.exports), json!([udp]));
    assert_eq!(
        forwards.describe(MachineId::ephemeral(), &config.exports),
        json!([])
    );
    assert_eq!(forwards.describe(id, &BTreeMap::new()), json!([]));
    assert_eq!(Forwards::default().describe(id, &config.exports), json!([]));
    assert!(
        parse(json!([
            udp,
            mapping(MachineId::ephemeral(), address, Protocol::Udp)
        ]))
        .is_err()
    );
    for addr in [
        "0.0.0.0:9000",
        "127.0.0.1:0",
        "127.0.0.1:80",
        "239.1.1.1:9000",
        "localhost:9000",
    ] {
        assert!(parse(json!([mapping(id, addr, Protocol::Udp)])).is_err());
    }
    let mut bad = udp.clone();
    bad["guestPort"] = json!(8080);
    assert!(parse(json!([bad])).is_err());
    let mut bad = udp.clone();
    bad["service"] = json!("unknown.name");
    assert!(parse(json!([bad])).is_err());
    Ok(())
}

#[tokio::test]
async fn an_occupied_port_releases_the_whole_reservation() -> Result<()> {
    let id = MachineId::ephemeral();
    let udp = net::UdpSocket::bind("127.0.0.1:0")?;
    let address = udp.local_addr()?;
    let mut tcp = mapping(id, &address.to_string(), Protocol::Tcp);
    tcp["service"] = json!("database");
    let forwards = Forwards::parse(
        json!([tcp, mapping(id, &address.to_string(), Protocol::Udp)])
            .to_string()
            .as_bytes(),
    )?;
    let config = Config::parse(json!({"exports":{
        "database":{"protocol":"tcp","port":5432},"music":{"protocol":"udp","port":9000}
    }}))?;
    let ports = Ports::default();
    let error = ports
        .reserve(&forwards, id, &config)
        .err()
        .context("Port should be busy")?;
    assert!(matches!(
        ProjectError::from(error),
        ProjectError::PortUnavailable {
            protocol: "UDP",
            ..
        }
    ));
    let _free_tcp = net::TcpListener::bind(address)?;
    Ok(())
}

#[tokio::test]
async fn queued_udp_is_bounded_and_cancelled_on_export_removal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project = MachineId::ephemeral();
    let address = net::UdpSocket::bind("127.0.0.1:0")?.local_addr()?;
    let forwards = Forwards::parse(
        json!([mapping(project, &address.to_string(), Protocol::Udp)])
            .to_string()
            .as_bytes(),
    )?;
    let pool = Pool::new(Workspace::open(dir.path())?, forwards);
    let unit = pool.publication_unit(MachineId::ephemeral()).await?;
    let config = Config::parse(json!({"exports":{"music":{"protocol":"udp","port":9000}}}))?;
    // Hold the lifecycle lock to simulate a cold boot.
    let mut live = unit.state.lock().await;
    let ports = &mut live.ports;
    let reservation = ports.reserve(&pool.0.forwards, project, &config)?;
    let sender = UdpSocket::bind("127.0.0.1:0").await?;
    sender.send_to(b"before publish", address).await?;
    ports.replace(reservation.listen()?, &pool, &unit).await;
    for i in 0..40 {
        sender.send_to(&[i], address).await?;
    }
    let drops = || unit.node.ingress_drops.load(Ordering::Relaxed);
    timeout(Duration::from_secs(2), async {
        while drops() < 8 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(drops(), 8);
    assert_eq!(unit.node.capacity.available_permits(), 63);
    let removed = ports.reserve(&pool.0.forwards, project, &Config::default())?;
    timeout(
        Duration::from_secs(2),
        ports.replace(removed.listen()?, &pool, &unit),
    )
    .await?;
    assert_eq!(drops(), 40);
    assert_eq!(pool.sample().await.drops, 40);
    assert_eq!(unit.node.capacity.available_permits(), 64);
    assert!(!ports.listening());
    assert!(live.running.is_none());
    let _free = net::UdpSocket::bind(address)?;
    Ok(())
}

#[tokio::test]
async fn tcp_binds_before_install_without_accepting_and_only_matches_declared_protocol()
-> Result<()> {
    let project = MachineId::ephemeral();
    let address = net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let forwards = Forwards::parse(
        json!([mapping(project, &address.to_string(), Protocol::Tcp)])
            .to_string()
            .as_bytes(),
    )?;
    let ports = Ports::default();
    let udp = Config::parse(json!({"exports":{"music":{"protocol":"udp","port":9000}}}))?;
    assert!(ports.reserve(&forwards, project, &udp)?.0.is_empty());
    let tcp = Config::parse(json!({"exports":{"music":{"protocol":"tcp","port":9000}}}))?;
    let staged = ports.reserve(&forwards, project, &tcp)?;
    assert!(TcpStream::connect(address).await.is_err());
    let ready = staged.listen()?;
    let _connection = TcpStream::connect(address).await?;
    drop(ready);
    assert!(TcpStream::connect(address).await.is_err());
    Ok(())
}

#[tokio::test]
async fn startup_only_restores_active_publications_and_leaves_them_asleep() -> Result<()> {
    use crate::store::{App, Brief, Starter};
    let dir = tempfile::tempdir()?;
    let site = Workspace::open(dir.path())?;
    let project = site.create_for(
        Brief {
            title: "Music".into(),
            description: String::new(),
            starter: Starter::Blank,
        },
        "alice",
    )?;
    let owner = project.id;
    let vm = MachineId::ephemeral();
    let blocked = net::UdpSocket::bind("127.0.0.1:0")?;
    let addr = blocked.local_addr()?;
    let settings = json!([mapping(owner, &addr.to_string(), Protocol::Udp)]).to_string();
    let start = || -> Result<Pool> {
        Ok(Pool::new(
            site.clone(),
            Forwards::parse(settings.as_bytes())?,
        ))
    };
    let commit = "a".repeat(40);
    let mut app = App {
        ready: true,
        commit: Some(commit.clone()),
        ..Default::default()
    };
    let services = Config::parse(json!({"exports":{"music":{"protocol":"udp","port":9000}}}))?;
    let project = site
        .save_turn(
            project,
            &mut app,
            TurnEvidence {
                services,
                ..Default::default()
            },
        )?
        .unwrap();
    site.save_publication(owner, project.revision, "alice", vm, 1, &commit, false)?;
    // An edit removes the draft export, but the publication still needs the port.
    app.commit = Some("b".repeat(40));
    let project = site.finish_turn(project, &app)?.unwrap();
    let busy = start()?;
    busy.restore_forwards().await?;
    assert!(!busy.unit(vm).await?.state.lock().await.ports.listening());
    drop(blocked);
    let host = start()?;
    host.restore_forwards().await?;
    let unit = host.unit(vm).await?;
    {
        let live = unit.state.lock().await;
        assert!(live.ports.listening());
        assert!(live.running.is_none());
    }
    assert!(net::UdpSocket::bind(addr).is_err());
    host.shutdown().await;
    let saved = site.releases(owner)?[0]["id"].as_str().unwrap().to_owned();
    site.save_publication(
        owner,
        project.revision,
        "alice",
        vm,
        2,
        &"c".repeat(40),
        false,
    )?;
    let preview = start()?;
    assert_eq!(preview.preview_forwards(owner, None).await?, json!([]));
    assert_eq!(
        preview.preview_forwards(owner, Some(saved.clone())).await?,
        json!([mapping(owner, &addr.to_string(), Protocol::Udp)])
    );
    site.unpublish(owner, project.revision, "alice")?;
    assert!(preview.preview_forwards(owner, Some(saved)).await.is_err());
    let offline = start()?;
    offline.restore_forwards().await?;
    assert!(offline.0.units.lock().await.is_empty());
    let _free = net::UdpSocket::bind(addr)?;
    Ok(())
}

#[tokio::test]
async fn approved_ports_follow_only_the_exact_export_across_publications() -> Result<()> {
    use crate::store::{Brief, Starter};
    let dir = tempfile::tempdir()?;
    let site = Workspace::open(dir.path())?;
    let project = site
        .create_for(
            Brief {
                title: "Music".into(),
                description: String::new(),
                starter: Starter::Blank,
            },
            "alice",
        )?
        .id;
    let addr = "127.42.0.2:19000";
    site.connect()?.execute(
        "INSERT INTO port_requests(project,service,protocol,port,reason,status,listen)
         VALUES(?1,'music','udp',9000,'Controller','approved',?2)",
        rusqlite::params![project, addr],
    )?;
    let pool = Pool::new(site.clone(), Forwards::default());
    let forwards = pool.forwards().await?;
    let config = Config::parse(json!({"exports":{"music":{"protocol":"udp","port":9000}}}))?;
    let approved = mapping(project, addr, Protocol::Udp);
    assert_eq!(
        forwards.describe(project, &config.exports),
        json!([approved])
    );
    assert_eq!(
        forwards.describe(MachineId::ephemeral(), &config.exports),
        json!([])
    );
    for (name, protocol, port) in [
        ("music", "udp", 9001),
        ("music", "tcp", 9000),
        ("other", "udp", 9000),
    ] {
        let different =
            Config::parse(json!({"exports":{(name):{"protocol":protocol,"port":port}}}))?;
        assert_eq!(forwards.describe(project, &different.exports), json!([]));
    }
    let duplicate = Forwards::parse(json!([approved]).to_string().as_bytes())?;
    assert!(Pool::new(site, duplicate).forwards().await.is_err());
    for owner in ["local", "alice"] {
        let err = pool
            .review_port(owner, 1, Decision::Revoke)
            .await
            .unwrap_err();
        assert!(matches!(
            ProjectError::from(err),
            ProjectError::OperatorRequired
        ));
    }
    Ok(())
}

#[tokio::test]
async fn automatic_review_applies_once_and_keeps_operator_decisions() -> Result<()> {
    use crate::ports::{Automatic, PortRequest, Status};
    use crate::store::{App, Brief, Starter};
    let dir = tempfile::tempdir()?;
    let site = Workspace::open(dir.path())?;
    let ip = "127.42.0.7";
    let busy = net::UdpSocket::bind((ip, 19000))?;
    let busy_port = busy.local_addr()?.port();
    let project = site.create_for(
        Brief {
            title: "Music".into(),
            description: String::new(),
            starter: Starter::Blank,
        },
        "alice",
    )?;
    let id = project.id;
    let services = Config::parse(json!({"exports":{
        "prior":{"protocol":"udp","port":19001},
        "taken":{"protocol":"udp","port":busy_port},
        "file":{"protocol":"udp","port":19002},
        "free":{"protocol":"udp","port":19003},
        "queued":{"protocol":"udp","port":19004}
    }}))?;
    let mut app = App {
        ready: true,
        commit: Some("a".repeat(40)),
        ..Default::default()
    };
    site.save_turn(
        project,
        &mut app,
        TurnEvidence {
            services,
            ..Default::default()
        },
    )?
    .unwrap();
    let file = mapping(
        MachineId::ephemeral(),
        &format!("{ip}:19002"),
        Protocol::Udp,
    );
    let mut pool = Pool::new(
        site.clone(),
        Forwards::parse(json!([file]).to_string().as_bytes())?,
    );
    Arc::get_mut(&mut pool.0)
        .unwrap()
        .network_operators
        .insert("admin".into());
    let config = |revision: i64, address: Option<&str>| {
        serde_json::from_value::<PortPolicy>(json!({
            "revision":revision,"autoAccept":address
        }))
    };
    let request = |service: &str, port| {
        site.request_saved_port(
            id,
            &PortRequest {
                service: service.into(),
                protocol: Protocol::Udp,
                port,
                reason: "Send music.".into(),
            },
        )
    };
    let get = |name: &str| -> Result<_> {
        site.port_requests(Some(id), None)?
            .into_iter()
            .find(|r| r.request.service == name)
            .context("Missing request")
    };

    request("prior", 19001)?;
    pool.set_port_policy("admin", config(0, Some(ip))?).await?;
    request("prior", 19001)?;
    request("taken", busy_port)?;
    request("file", 19002)?;
    request("free", 19003)?;
    assert_eq!(get("free")?.automatic, Some(Automatic::Queued));
    // Standalone clients can save while the guest is editing. The host waits.
    let unit = pool.unit(id).await?;
    let edit = unit.edit.lock().await;
    pool.process_port_requests().await;
    assert_eq!(get("free")?.status, Status::Pending);
    drop(edit);
    pool.process_port_requests().await;
    let approved = get("free")?;
    assert_eq!(approved.automatic, Some(Automatic::Accepted));
    assert_eq!(approved.status, Status::Approved);
    assert_eq!(approved.listen, Some(format!("{ip}:19003").parse()?));
    drop(busy);
    request("taken", busy_port)?;
    pool.process_port_requests().await;
    for name in ["taken", "file"] {
        let blocked = get(name)?;
        assert_eq!(blocked.automatic, Some(Automatic::Blocked));
        assert_eq!(blocked.status, Status::Pending);
        assert!(blocked.listen.is_none());
    }
    assert_eq!(get("prior")?.automatic, None);
    assert_eq!(get("prior")?.status, Status::Pending);

    // An operator may choose a different port for a blocked request. A
    // collision with another approval must leave this request untouched.
    let assign = |listen| Decision::Approve {
        listen,
        expected: Status::Pending,
    };
    let taken = get("taken")?;
    assert!(
        pool.review_port("admin", taken.id, assign(approved.listen.unwrap()))
            .await
            .is_err()
    );
    assert_eq!(get("taken")?.automatic, Some(Automatic::Blocked));
    pool.review_port("admin", taken.id, assign(format!("{ip}:19005").parse()?))
        .await?;
    assert_eq!(get("taken")?.automatic, None);
    assert_eq!(get("taken")?.status, Status::Approved);
    pool.review_port("admin", approved.id, Decision::Revoke)
        .await?;
    pool.review_port("admin", get("file")?.id, Decision::Deny)
        .await?;
    request("file", 19002)?;
    request("free", 19003)?;
    request("queued", 19004)?;
    pool.set_port_policy("admin", config(1, None)?).await?;
    pool.set_port_policy("admin", config(2, Some(ip))?).await?;
    pool.process_port_requests().await;
    assert_eq!(get("queued")?.status, Status::Pending);
    assert_eq!(get("queued")?.automatic, None);
    assert_eq!(get("free")?.status, Status::Revoked);
    assert_eq!(get("file")?.status, Status::Denied);
    assert_eq!(get("taken")?.status, Status::Approved);
    Ok(())
}

#[test]
fn service_ports_cannot_claim_the_http_or_metrics_listener() {
    let rules = Forwards {
        reserved: vec![7842, 9091],
        ..Default::default()
    };
    for port in [7842, 9091] {
        let listen = SocketAddrV4::new(net::Ipv4Addr::LOCALHOST, port);
        assert!(rules.check_port(Protocol::Tcp, listen).is_err());
        assert!(rules.check_port(Protocol::Udp, listen).is_ok());
    }
}

#[tokio::test]
async fn a_saved_approval_on_a_newly_reserved_port_can_be_reassigned_after_restart() -> Result<()> {
    use crate::ports::Status;
    use crate::store::{App, Brief, Starter};
    let dir = tempfile::tempdir()?;
    let site = Workspace::open(dir.path())?;
    let project = site.create_for(
        Brief {
            title: "Player".into(),
            description: String::new(),
            starter: Starter::Blank,
        },
        "alice",
    )?;
    let id = project.id;
    let services = Config::parse(json!({"exports":{
        "control":{"protocol":"tcp","port":9001},
        "music":{"protocol":"udp","port":9000}
    }}))?;
    let mut app = App {
        ready: true,
        commit: Some("a".repeat(40)),
        ..Default::default()
    };
    site.save_turn(
        project,
        &mut app,
        TurnEvidence {
            services,
            ..Default::default()
        },
    )?
    .unwrap();
    let addr = "127.0.0.1:9091";
    site.connect()?.execute(
        "INSERT INTO port_requests(project,service,protocol,port,reason,status,listen)
         VALUES(?1,'control','tcp',9001,'Remote','approved',?2),
               (?1,'music','udp',9000,'Music','approved',?2)",
        rusqlite::params![id, addr],
    )?;

    // Monitoring now owns TCP 9091. UDP on the same number is still available.
    let mut pool = Pool::new(
        site,
        Forwards {
            reserved: vec![9091],
            ..Default::default()
        },
    );
    Arc::get_mut(&mut pool.0)
        .unwrap()
        .network_operators
        .insert("admin".into());
    pool.restore_forwards().await?;
    assert_eq!(
        pool.preview_forwards(id, None).await?,
        json!([mapping(id, addr, Protocol::Udp)])
    );
    let (_, records) = pool.requests("alice".into()).await?;
    let blocked = records.iter().find(|r| r.reserved).unwrap();
    assert_eq!(blocked.status, Status::Approved);
    assert_eq!(blocked.request.service, "control");
    assert!(!blocked.listening);
    assert_eq!(blocked.listen, Some(addr.parse()?));
    pool.review_port("admin", blocked.id, Decision::Revoke)
        .await?;
    let reassign = |listen| Decision::Approve {
        listen,
        expected: Status::Revoked,
    };
    assert!(
        pool.review_port("admin", blocked.id, reassign(addr.parse()?))
            .await
            .is_err()
    );
    pool.review_port("admin", blocked.id, reassign("127.0.0.1:19001".parse()?))
        .await?;
    assert_eq!(
        pool.preview_forwards(id, None)
            .await?
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let (_, reassigned) = pool.requests("alice".into()).await?;
    assert!(reassigned.iter().all(|r| !r.reserved));
    Ok(())
}
