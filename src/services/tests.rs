use super::*;
use crate::store::{App, Brief, Project, Starter, TurnEvidence};

fn project(site: &Workspace, owner: &str, title: &str) -> Result<Project> {
    site.create_for(
        Brief {
            title: title.into(),
            description: String::new(),
            starter: Starter::Blank,
        },
        owner,
    )
}

fn save(site: &Workspace, project: Project, config: Value) -> Result<Project> {
    let mut app = App {
        ready: true,
        commit: Some(format!("{:040x}", project.revision)),
        ..Default::default()
    };
    let evidence = TurnEvidence {
        services: Config::parse(config)?,
        ..Default::default()
    };
    site.save_turn(project, &mut app, evidence)?
        .context("Save failed")
}

fn forecast(port: u16) -> Value {
    json!({"exports": {"forecast": {"protocol":"tcp", "port":port}}})
}

fn weather(project: MachineId) -> Value {
    json!({"imports": {
        "weather": {"project":project,"service":"forecast","protocol":"tcp","port":19000}
    }})
}

#[test]
fn validates_addresses_names_protocols_and_ports() -> Result<()> {
    let import = weather(MachineId::ephemeral())["imports"]["weather"].clone();
    assert_eq!(Config::parse(json!({}))?, Config::default());
    for bad in [
        Value::Null,
        json!([{}, {}]),
        json!({"imports": []}),
        json!({"imports": {"weather ": import}}),
        json!({"imports": {"weather": {"project":"not a machine","service":"forecast","protocol":"tcp","port":19000}}}),
        json!({"exports": {"weather": {"protocol":"http","port":9000}}}),
        json!({"exports": {"weather": {"protocol":"tcp","port":9000,"host":"example.com"}}}),
        json!({"exports": {"weather": {"protocol":"tcp","port":65536}}}),
        json!({"exports": {"a": {"protocol":"tcp","port":9000},"b":{"protocol":"tcp","port":9000}}}),
        // Both names map to 127.174.127.164 in the guest.
        json!({"imports": {"service-1190":import,"service-4967":import}}),
    ] {
        assert!(Config::parse(bad).is_err());
    }
    for alias in [
        "",
        "-alias",
        "alias-",
        "name.lumi",
        "New",
        "ñ",
        &"x".repeat(64),
    ] {
        assert!(Config::parse(json!({"imports": {alias: import}})).is_err());
    }
    for port in [0, 1023, 8080, 40587] {
        assert!(Config::parse(forecast(port)).is_err());
        let mut bad = import.clone();
        bad["port"] = json!(port);
        assert!(Config::parse(json!({"imports":{"service":bad}})).is_err());
    }
    let mut exports = json!({});
    for i in 0..128 {
        exports[format!("export-{i}")] = json!({"protocol":"tcp","port":9000 + i});
    }
    Config::parse(json!({"exports":exports}))?;
    exports["extra"] = json!({"protocol":"tcp","port":65535});
    assert!(Config::parse(json!({"exports":exports})).is_err());
    Config::parse(json!({"exports":{
        "tcp":{"protocol":"tcp","port":1024}, "udp":{"protocol":"udp","port":1024}
    }}))?;
    Ok(())
}

#[test]
fn only_the_matching_declared_service_in_the_callers_scope_can_resolve() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Workspace::open(dir.path())?;
    let provider = save(&db, project(&db, "alice", "Weather")?, forecast(9000))?;
    let other = save(&db, project(&db, "bob", "Private")?, forecast(9001))?;
    let caller = project(&db, "alice", "Dashboard")?;
    let id = caller.id;
    let config = json!({
        "exports": forecast(9002)["exports"],
        "imports": {
            "weather":weather(provider.id)["imports"]["weather"],
            "private":weather(other.id)["imports"]["weather"],
            "self":weather(id)["imports"]["weather"],
            "unknown":weather(MachineId::ephemeral())["imports"]["weather"],
            "missing":{"project":provider.id,"protocol":"tcp","port":19001,"service":"absent"},
            "mismatch":{"project":provider.id,"protocol":"udp","port":19002,"service":"forecast"}
        }
    });
    save(&db, caller, config)?;
    assert_eq!(
        db.resolve_service(id, "weather", Protocol::Tcp)?,
        (provider.id, 9000)
    );
    assert!(db.resolve_service(id, "weather", Protocol::Udp).is_err());
    assert!(db.resolve_service(id, "mismatch", Protocol::Udp).is_err());
    for alias in ["private", "self", "missing", "unknown", "undeclared"] {
        assert!(db.resolve_service(id, alias, Protocol::Tcp).is_err());
    }
    assert_eq!(
        db.service_directory(id)?,
        json!([{
            "project":provider.id, "title":"Weather", "service":"forecast", "protocol":"tcp", "port":9000
        }])
    );
    let apps = db.network_apps("alice")?;
    assert_eq!(apps.len(), 2);
    assert_eq!(apps[0]["imports"]["weather"]["port"], 19000);
    assert_eq!(apps[1]["exports"]["forecast"]["port"], 9000);
    Ok(())
}

#[test]
fn publications_resolve_only_the_last_accepted_release_and_never_fall_back() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Workspace::open(dir.path())?;
    let app = save(&db, project(&db, "alice", "Weather")?, forecast(9000))?;
    let caller = save(&db, project(&db, "alice", "Dashboard")?, weather(app.id))?;
    let public = MachineId::ephemeral();
    let receiver = MachineId::ephemeral();
    let call = || db.resolve_service(public, "weather", Protocol::Tcp);
    let commit = "a".repeat(40);
    db.save_publication(
        caller.id,
        caller.revision,
        "alice",
        public,
        1,
        &commit,
        false,
    )?;
    assert!(call().is_err());
    assert_eq!(db.service_directory(public)?, json!([]));

    db.save_publication(app.id, app.revision, "alice", receiver, 1, &commit, false)?;
    let moved = save(&db, app.clone(), forecast(9001))?;
    assert_eq!(
        db.resolve_service(caller.id, "weather", Protocol::Tcp)?,
        (app.id, 9001)
    );
    assert_eq!(call()?, (receiver, 9000));
    assert!(
        db.save_publication(app.id, app.revision, "alice", receiver, 1, &commit, false)
            .is_err()
    );
    assert_eq!(call()?, (receiver, 9000));
    let listed = db.service_directory(public)?;
    assert_eq!(listed[0]["project"], json!(app.id));
    assert_eq!(listed[0]["port"], 9000);

    db.save_publication(
        app.id,
        moved.revision,
        "alice",
        receiver,
        2,
        &"b".repeat(40),
        false,
    )?;
    assert_eq!(call()?, (receiver, 9001));
    db.unpublish(app.id, moved.revision, "alice")?;
    assert!(call().is_err());
    assert!(db.service_config(receiver).is_err());
    assert_eq!(db.service_directory(public)?, json!([]));
    db.save_publication(
        app.id,
        moved.revision,
        "alice",
        receiver,
        2,
        &"b".repeat(40),
        false,
    )?;
    assert_eq!(call()?, (receiver, 9001));
    db.unpublish(caller.id, caller.revision, "alice")?;
    assert!(call().is_err());
    assert_eq!(db.service_directory(public)?, json!([]));
    Ok(())
}

#[test]
fn chat_only_turn_cannot_rebind_listeners_on_a_saved_commit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Workspace::open(dir.path())?;
    let provider = save(&db, project(&db, "local", "Weather")?, forecast(9000))?;
    let mut app = db.app(provider.id)?;
    let services = Config::parse(forecast(9001))?;
    let evidence = TurnEvidence {
        services,
        ..Default::default()
    };
    let saved = db.save_turn(provider, &mut app, evidence)?.unwrap();
    assert_eq!(db.versions(saved.id)?.len(), 1);
    assert_eq!(db.service_config(saved.id)?, Config::parse(forecast(9000))?);
    Ok(())
}

#[test]
fn fork_rename_failed_save_and_restore_preserve_project_bindings() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Workspace::open(dir.path())?;
    let app = save(&db, project(&db, "local", "Weather")?, forecast(9000))?;
    let caller = save(&db, project(&db, "local", "Dashboard")?, weather(app.id))?;
    let target = || db.resolve_service(caller.id, "weather", Protocol::Tcp);
    let fork = MachineId::ephemeral();
    let commit = db.accepted_commit(app.id)?.unwrap();
    db.save_fork(app.id, app.revision, "local", fork, &commit)?;
    assert_eq!(db.service_config(fork)?, db.service_config(app.id)?);
    let mut renamed = app.clone();
    renamed.brief.title = "New title".into();
    let renamed = db.update(renamed)?.unwrap();
    assert!(save(&db, app.clone(), forecast(9001)).is_err());
    assert_eq!(target()?, (app.id, 9000));

    let sql = db.connect()?;
    sql.execute_batch(
        "CREATE TRIGGER reject_save BEFORE UPDATE ON apps
         BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
    )?;
    assert!(save(&db, renamed.clone(), forecast(9002)).is_err());
    assert_eq!(target()?, (app.id, 9000));
    sql.execute_batch("DROP TRIGGER reject_save")?;
    let deleted = save(&db, renamed, json!({}))?;
    assert!(target().is_err());
    save(&db, deleted, forecast(9000))?;
    let reopened = Workspace::open(dir.path())?;
    assert_eq!(
        reopened.resolve_service(caller.id, "weather", Protocol::Tcp)?,
        (app.id, 9000)
    );
    Ok(())
}

#[test]
fn forked_services_stay_in_scope_and_imports_keep_their_original_target() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Workspace::open(dir.path())?;
    let provider = save(&db, project(&db, "alice", "Weather")?, forecast(9000))?;
    let caller = save(
        &db,
        project(&db, "alice", "Dashboard")?,
        weather(provider.id),
    )?;
    let fork = |source: &Project| {
        let commit = db.accepted_commit(source.id)?.unwrap();
        db.save_fork(
            source.id,
            source.revision,
            "alice",
            db.new_machine_id()?,
            &commit,
        )
    };
    let copy = fork(&provider)?;
    let consumer = fork(&caller)?;
    let stranger = save(&db, project(&db, "bob", "Dashboard")?, weather(copy.id))?;

    let visible = db.service_directory(consumer.id)?;
    assert_eq!(visible.as_array().unwrap().len(), 2);
    assert_eq!(visible[0]["project"], json!(copy.id));
    assert_eq!(visible[1]["project"], json!(provider.id));
    assert_eq!(db.service_directory(stranger.id)?, json!([]));
    assert!(
        db.resolve_service(stranger.id, "weather", Protocol::Tcp)
            .is_err()
    );
    assert_eq!(
        db.resolve_service(consumer.id, "weather", Protocol::Tcp)?,
        (provider.id, 9000)
    );

    // A single remaining export with the same name must not capture the old import.
    save(&db, provider, json!({}))?;
    assert!(
        db.resolve_service(consumer.id, "weather", Protocol::Tcp)
            .is_err()
    );
    let rebound = save(&db, caller, weather(copy.id))?;
    assert_eq!(
        db.resolve_service(rebound.id, "weather", Protocol::Tcp)?,
        (copy.id, 9000)
    );
    Ok(())
}

#[test]
fn fresh_workspace_has_no_message_bus_tables_or_views() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Workspace::open(dir.path())?;
    let bus_objects: Option<String> = db.connect()?.query_row(
        "SELECT group_concat(name) FROM sqlite_schema
         WHERE type IN ('table', 'view') AND name GLOB 'bus_*'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(bus_objects, None);
    Ok(())
}

#[test]
fn incompatible_workspaces_are_rejected_before_schema_changes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let sql = rusqlite::Connection::open(dir.path().join("lumi.sqlite3"))?;
    sql.execute_batch("PRAGMA user_version=1; CREATE TABLE drafts(id TEXT PRIMARY KEY);")?;
    assert!(Workspace::open(dir.path()).is_err());
    assert!(!sql.table_exists(None, "app_versions")?);
    assert_eq!(
        sql.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
        1
    );
    Ok(())
}
