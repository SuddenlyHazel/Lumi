use super::*;
use rusqlite::{Connection, params};

const WINDOWS: [(i64, i64); 3] = [(5, 3600), (60, 86400), (3600, 30 * 86400)];

#[derive(Serialize)]
pub(super) struct Thresholds {
    cpu: u8,
    memory: u8,
    disk: u8,
}

impl Thresholds {
    pub(super) fn load() -> Result<Self> {
        fn percent(key: &str, default: u8) -> Result<u8> {
            let Ok(raw) = std::env::var(key) else {
                return Ok(default);
            };
            raw.parse()
                .ok()
                .filter(|v| (1..=100).contains(v))
                .with_context(|| format!("Set {key} to a percentage from 1 to 100."))
        }
        Ok(Self {
            cpu: percent("LUMI_ALERT_CPU", 90)?,
            memory: percent("LUMI_ALERT_MEMORY", 90)?,
            disk: percent("LUMI_ALERT_DISK", 90)?,
        })
    }
}

fn sample(db: &Connection, at: i64, vm: &str, source: &Value, memory: &str) -> Result<()> {
    let Some(bytes) = source[memory].as_u64() else {
        return Ok(());
    };
    let mut insert = db.prepare_cached(
        "INSERT INTO ops_samples VALUES(?1,?2,?3,?4,?5,?6,?7,1,?8)
        ON CONFLICT(vm,step,at) DO UPDATE SET cpu=cpu+excluded.cpu,ticks=ticks+excluded.ticks,
        memory=memory+excluded.memory,disk=disk+excluded.disk,samples=samples+1,last_active=excluded.last_active",
    )?;
    for (step, _) in WINDOWS {
        insert.execute(params![
            vm,
            step,
            at - at % step,
            source["cpu"].as_f64().unwrap_or_default(),
            source["cpu"].is_number(),
            bytes,
            source["disk"].as_u64().unwrap_or_default(),
            source["lastActive"].as_i64()
        ])?;
    }
    Ok(())
}

pub(super) fn since(step: i64) -> Result<i64> {
    let (_, window) = WINDOWS
        .into_iter()
        .find(|v| v.0 == step)
        .context(ProjectError::BadRequest("Invalid time range."))?;
    Ok(now() - window)
}

pub(super) fn series(site: &Workspace, vm: &str, step: i64) -> Result<Vec<Value>> {
    let db = site.connect()?;
    let mut q = db.prepare(
        "SELECT at,cpu/nullif(ticks,0),memory/samples,disk/samples FROM ops_samples
        WHERE vm=?1 AND step=?2 AND at>=?3 ORDER BY at",
    )?;
    Ok(q.query_map(params![vm, step, since(step)?], |r| {
        Ok(json!([
            r.get::<_, i64>(0)?,
            r.get::<_, Option<f64>>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?
        ]))
    })?
    .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn trim(db: &Connection, at: i64) -> Result<()> {
    for (step, window) in WINDOWS {
        db.execute(
            "DELETE FROM ops_samples WHERE step=?1 AND at<?2",
            params![step, at - window],
        )?;
    }
    db.execute("DELETE FROM ops_wakes WHERE started<?1", [at - 30 * 86400])?;
    db.execute("DELETE FROM ops_events WHERE at<?1 OR id<=(SELECT id FROM ops_events ORDER BY id DESC LIMIT 1 OFFSET 50000)",[at-30*86400])?;
    db.execute(
        "DELETE FROM ops_alerts WHERE resolved<?1",
        [at - 30 * 86400],
    )?;
    Ok(())
}

fn number(v: &Value) -> f64 {
    v.as_f64().unwrap_or_default()
}

#[derive(Default)]
struct Streak {
    count: u8,
    boot: Option<String>,
    last_report: Option<i64>,
}

struct Issue {
    vm: Option<String>,
    message: String,
    // Only supervisor issues depend on the slower guest sampling clock.
    report: Option<(String, i64)>,
}

impl Issue {
    fn host(message: String) -> Self {
        Self {
            vm: None,
            message,
            report: None,
        }
    }
}

fn violations(board: &Value, settings: &Thresholds) -> HashMap<String, Issue> {
    let mut issues = HashMap::new();
    let host = &board["host"];
    for (name, value, limit) in [
        ("CPU", number(&host["cpu"]), settings.cpu),
        (
            "memory",
            100. * number(&host["memory"]) / number(&host["total"]),
            settings.memory,
        ),
        (
            "disk",
            100. * (1. - number(&host["free"]) / number(&host["size"])),
            settings.disk,
        ),
    ] {
        if value >= limit as f64 {
            issues.insert(
                name.to_owned(),
                Issue::host(format!("Host {name} at or above {limit}%")),
            );
        }
    }
    if board["limit"] != 0 && board["reserved"] == board["limit"] {
        issues.insert(
            "capacity".into(),
            Issue::host("All machine slots in use".into()),
        );
    }
    for app in board["machines"].as_array().unwrap() {
        let id = app["id"].as_str().unwrap();
        let mut issue = |key: &str, message: &str, guest: bool| {
            let report = if guest {
                let (Some(boot), Some(at)) = (app["boot"].as_str(), app["guest"]["at"].as_i64())
                else {
                    return;
                };
                Some((boot.to_owned(), at))
            } else {
                None
            };
            issues.insert(
                format!("{id}/{key}"),
                Issue {
                    vm: Some(id.to_owned()),
                    message: message.to_owned(),
                    report,
                },
            );
        };
        let report = &app["guest"]["report"];
        if report["web"] == false || app["guest"].is_object() && report.is_null() {
            issue("web", "Web service unavailable", true);
        }
        if let Some(jobs) = report["jobs"].as_array() {
            for job in jobs {
                if matches!(job["state"].as_str(), Some("failed" | "retrying")) {
                    let name = job["name"].as_str().unwrap_or("Job");
                    issue(
                        &format!("job/{name}"),
                        &format!("{name} is {}", job["state"].as_str().unwrap()),
                        true,
                    );
                }
            }
        }
        if app["always"] == true && app["state"] == "stopped" {
            issue("offline", "Always-on machine stopped", false);
        }
        if app["forwards"]
            .as_array()
            .is_some_and(|ports| ports.iter().any(|p| p["listening"] == false))
        {
            issue("port", "Host port unavailable", false);
        }
        if app["error"].is_string() {
            issue("network", "Network connection failed", false);
        }
    }
    issues
}

// Require three readings. Keep incidents open across restarts until a fresh
// observation clears them. Each transition is also part of the event journal.
#[derive(Default)]
pub(super) struct Alerts(HashMap<String, Streak>);

impl Alerts {
    pub(super) fn update(
        &mut self,
        db: &Connection,
        at: i64,
        board: &Value,
        settings: &Thresholds,
    ) -> Result<Vec<Value>> {
        let issues = violations(board, settings);
        self.0.retain(|key, _| issues.contains_key(key));
        let mut active = HashMap::new();
        let mut query =
            db.prepare("SELECT key,vm,message,since FROM ops_alerts WHERE resolved IS NULL")?;
        let rows = query.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (key, vm, message, since) = row?;
            let unknown = vm.as_ref().is_some_and(|id| {
                board["machines"].as_array().unwrap().iter().any(|a| {
                    a["id"] == *id
                        && (a["state"] == "busy"
                            || (matches!(a["state"].as_str(), Some("idle" | "active"))
                                && a["guest"].is_null()
                                && (key.ends_with("/web") || key.contains("/job/"))))
                })
            });
            if issues.contains_key(&key)
                || unknown
                || (key == "CPU" && board["host"]["cpu"].is_null())
            {
                active.insert(
                    key.clone(),
                    json!({"key":key,"vm":vm,"message":message,"since":since}),
                );
            } else {
                db.execute(
                    "UPDATE ops_alerts SET resolved=?1 WHERE key=?2",
                    params![at, key],
                )?;
                db.execute("INSERT INTO ops_events(at,vm,component,level,message) VALUES(?1,?2,'alert','info',?3)",params![at,vm,format!("Resolved · {message}")])?;
            }
        }
        for (
            key,
            Issue {
                vm,
                message,
                report,
            },
        ) in issues
        {
            let streak = self.0.entry(key.clone()).or_default();
            if let Some((boot, stamp)) = report {
                if streak.boot.as_ref() != Some(&boot) {
                    *streak = Streak {
                        boot: Some(boot),
                        ..Default::default()
                    };
                }
                if streak.last_report.replace(stamp) == Some(stamp) {
                    continue;
                }
            }
            streak.count = streak.count.saturating_add(1);
            if streak.count < 3 || active.contains_key(&key) {
                continue;
            }
            db.execute(
                "INSERT OR REPLACE INTO ops_alerts VALUES(?1,?2,?3,?4,NULL)",
                params![key, vm, message, at],
            )?;
            db.execute("INSERT INTO ops_events(at,vm,component,level,message) VALUES(?1,?2,'alert','error',?3)",params![at,vm,message])?;
            active.insert(
                key.clone(),
                json!({"key":key,"vm":vm,"message":message,"since":at}),
            );
        }
        let mut list: Vec<_> = active.into_values().collect();
        list.sort_by_key(|v| std::cmp::Reverse(v["since"].as_i64()));
        Ok(list)
    }
}

#[derive(Default)]
pub(super) struct Collector {
    resources: resources::Sampler,
    alerts: Alerts,
    trimmed: i64,
}

impl Collector {
    pub(super) fn collect(
        &mut self,
        site: &Workspace,
        mut board: Value,
        settings: &Thresholds,
    ) -> Result<Value> {
        let at = now();
        board["at"] = json!(at);
        board["host"] =
            self.resources
                .sample(site.root(), at, board["machines"].as_array_mut().unwrap())?;
        let mut db = site.connect()?;
        let tx = db.transaction()?;
        sample(&tx, at, "", &board["host"], "memory")?;
        for app in board["machines"].as_array().unwrap() {
            sample(&tx, at, app["id"].as_str().unwrap(), app, "rss")?;
        }
        board["alerts"] = json!(self.alerts.update(&tx, at, &board, settings)?);
        board["thresholds"] = json!(settings);
        if at - self.trimmed >= 60 {
            trim(&tx, at)?;
            self.trimmed = at;
        }
        tx.commit()?;
        Ok(board)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollups_skip_missing_cpu_and_expire_independently() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let db = site.connect()?;
        let at = now() / 60 * 60 - 60;
        for (i, cpu) in [None, Some(30), Some(60)].into_iter().enumerate() {
            sample(
                &db,
                at + i as i64 * 5,
                "",
                &json!({"cpu":cpu,"memory":10*i,"disk":10}),
                "memory",
            )?;
        }
        assert_eq!(series(&site, "", 60)?, vec![json!([at, 45.0, 10, 10])]);
        assert_eq!(series(&site, "", 5)?.len(), 3);
        assert!(series(&site, "", 0).is_err());
        for (step, window) in WINDOWS {
            trim(&db, at + window + 20)?;
            assert!(series(&site, "", step)?.is_empty());
            if step != 3600 {
                assert_eq!(series(&site, "", 3600)?.len(), 1);
            }
        }
        Ok(())
    }

    #[test]
    fn incidents_reopen_after_recovery_without_duplicate_notifications() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?.connect()?;
        let settings = Thresholds {
            cpu: 90,
            memory: 90,
            disk: 90,
        };
        let mut board = json!({"host":{"cpu":91,"size":100,"free":1},"limit":1,"reserved":1,"machines":[
            {"id":"machine","state":"active","boot":"a","guest":{"at":1,"report":{"web":true,"jobs":[{"name":"job","state":"failed"}]}}}
        ]});
        let mut alerts = Alerts::default();
        for at in 1..=2 {
            assert!(alerts.update(&db, at, &board, &settings)?.is_empty())
        }
        assert_eq!(alerts.update(&db, 3, &board, &settings)?.len(), 3);
        // The host has three samples, but the failed job has only one.
        board["machines"][0]["guest"]["at"] = json!(21);
        assert_eq!(alerts.update(&db, 21, &board, &settings)?.len(), 3);
        board["machines"][0]["guest"]["at"] = json!(41);
        assert_eq!(alerts.update(&db, 41, &board, &settings)?.len(), 4);
        // Rebuild from persisted incidents. A busy VM is not a recovery.
        alerts = Alerts::default();
        board["machines"][0] = json!({"id":"machine","state":"busy"});
        assert_eq!(alerts.update(&db, 42, &board, &settings)?.len(), 4);
        let ok = json!({"host":{"cpu":20,"free":80,"size":100},"limit":0,"machines":[]});
        assert!(alerts.update(&db, 43, &ok, &settings)?.is_empty());
        assert_eq!(
            db.query_row("SELECT count(*) FROM ops_events", [], |r| r
                .get::<_, i64>(0))?,
            8
        );
        for at in 44..=46 {
            alerts.update(&db, at, &board, &settings)?;
        }
        assert_eq!(
            db.query_row("SELECT count(*) FROM ops_alerts WHERE since=46", [], |r| {
                r.get::<_, i64>(0)
            })?,
            3
        );
        Ok(())
    }
}
