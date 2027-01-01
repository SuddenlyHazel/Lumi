//! A narrow journal of platform events. Never ingest raw tracing fields,
//! request URIs, process arguments, guest stdout or deployment diagnostics.
use super::*;
use rusqlite::Connection;

pub(super) enum Record {
    Event(Event),
    Wake {
        id: uuid::Uuid,
        vm: MachineId,
        at: i64,
        reason: &'static str,
    },
    End {
        id: uuid::Uuid,
        elapsed: Duration,
    },
    Flush(tokio::sync::oneshot::Sender<()>),
}

impl Record {
    pub(super) fn insert(&self, db: &Connection) -> Result<()> {
        match self {
            Self::Event(event) => event.insert(db, None)?,
            Self::Wake { id, vm, at, reason } => {
                db.execute(
                    "INSERT INTO ops_wakes(boot,vm,started,reason) VALUES(?1,?2,?3,?4)",
                    params![id.to_string(), vm, at, reason],
                )?;
            }
            Self::End { id, elapsed } => {
                db.execute(
                    "UPDATE ops_wakes SET duration_ms=?1 WHERE boot=?2",
                    params![elapsed.as_millis() as u64, id.to_string()],
                )?;
            }
            Self::Flush(_) => (),
        }
        Ok(())
    }
}

pub(super) struct Event {
    pub at: i64,
    pub vm: Option<MachineId>,
    pub component: &'static str,
    pub error: bool,
    pub message: String,
    pub trace: Option<String>,
}

impl Event {
    fn insert(&self, db: &Connection, actor: Option<&str>) -> Result<()> {
        db.execute("INSERT INTO ops_events(at,vm,component,level,message,trace,actor) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![self.at,self.vm,self.component,if self.error{"error"}else{"info"},self.message,self.trace,actor])?;
        Ok(())
    }
}

pub(super) async fn write(pool: Pool, mut rx: mpsc::Receiver<Record>) {
    loop {
        let mut batch = Vec::new();
        if rx.recv_many(&mut batch, 128).await == 0 {
            break;
        }
        if pool
            .storage(move |site| {
                let mut db = site.connect()?;
                let tx = db.transaction()?;
                for entry in &batch {
                    entry.insert(&tx)?;
                }
                tx.commit()?;
                for entry in batch {
                    if let Record::Flush(done) = entry {
                        let _ = done.send(());
                    }
                }
                Ok(())
            })
            .await
            .is_err()
        {
            tracing::warn!("Operations journal unavailable");
        }
    }
}

pub(super) async fn audit(
    pool: &Pool,
    actor: &str,
    vm: Option<MachineId>,
    message: &str,
    error: bool,
) -> Result<()> {
    let entry = Event {
        at: now(),
        vm,
        component: "audit",
        error,
        message: message.to_owned(),
        trace: None,
    };
    let actor = actor.to_owned();
    pool.storage(move |site| entry.insert(&site.connect()?, Some(&actor)))
        .await
}

#[derive(Default, Deserialize)]
pub(super) struct Filter {
    vm: Option<MachineId>,
    role: Option<String>,
    level: Option<String>,
    component: Option<String>,
    q: Option<String>,
    owner: Option<String>,
    from: Option<i64>,
    until: Option<i64>,
    trace: Option<String>,
}

fn search(db: &Connection, f: Filter) -> Result<Value> {
    let mut stmt=db.prepare("WITH entries AS (
        SELECT at,vm,component,level,message,trace,actor,NULL AS deployment FROM ops_events
        UNION ALL
        SELECT cast(coalesce(s.finished_at,s.started_at) AS INTEGER),
               coalesce((SELECT vm FROM network_machines WHERE vm=d.target),d.project),
               'deployment',CASE WHEN s.status IN ('failed','interrupted') THEN 'error' ELSE 'info' END,
               d.kind||' · '||s.stage||' · '||s.status,NULL,NULL,d.id
        FROM deployment_stages s JOIN deployments d ON s.deployment=d.id
    )
    SELECT json_object('at',e.at,'vm',e.vm,'component',component,'level',level,'message',message,
        'trace',trace,'actor',actor,'title',m.title,'owner',m.owner,'role',CASE WHEN m.published THEN 'published'
        WHEN m.vm IS NOT NULL THEN 'draft' END,'deployment',deployment)
    FROM entries e LEFT JOIN network_machines m ON m.vm=e.vm
    WHERE (?1 IS NULL OR e.vm=?1) AND (?2 IS NULL OR m.published=(?2='published'))
        AND (?3 IS NULL OR level=?3) AND (?4 IS NULL OR component=?4)
        AND (?5 IS NULL OR instr(lower(concat_ws(' ',message,m.title,m.owner,e.vm,trace,actor,deployment)),lower(?5)))
        AND (?6 IS NULL OR m.owner=?6) AND e.at BETWEEN ?7 AND ?8 AND (?9 IS NULL OR trace=?9)
    ORDER BY e.at DESC LIMIT 250")?;
    let items = stmt.query_map(
        params![
            f.vm,
            f.role,
            f.level,
            f.component,
            f.q,
            f.owner,
            f.from.unwrap_or(0),
            f.until.unwrap_or(i64::MAX),
            f.trace
        ],
        |r| r.get::<_, Value>(0),
    )?;
    Ok(Value::Array(items.collect::<rusqlite::Result<_>>()?))
}

pub(super) async fn logs(Extension(pool): Extension<Pool>, Query(filter): Query<Filter>) -> Reply {
    Ok(Json(
        pool.storage(move |site| search(&site.connect()?, filter))
            .await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Brief, Starter};

    #[test]
    fn deployment_search_matches_roles_and_never_includes_output() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let app = site.create_for(
            Brief {
                title: "Library".into(),
                description: "".into(),
                starter: Starter::Blank,
            },
            "alice",
        )?;
        let id = site.start_deployment(app.id, app.revision, 0, "", "test")?;
        site.record_stage(
            app.id,
            &id,
            "build",
            "failed",
            None,
            Some(1),
            Some("private diagnostics"),
        )?;
        let db = site.connect()?;
        let filter = Filter {
            owner: Some("alice".into()),
            role: Some("draft".into()),
            q: Some("library".into()),
            level: Some("error".into()),
            ..Default::default()
        };
        let results = search(&db, filter)?;
        assert_eq!(results[0]["deployment"], id);
        assert!(!results.to_string().contains("private diagnostics"));
        for filter in [
            Filter {
                q: Some("private diagnostics".into()),
                ..Default::default()
            },
            Filter {
                role: Some("published".into()),
                ..Default::default()
            },
            Filter {
                owner: Some("bob".into()),
                ..Default::default()
            },
            Filter {
                until: Some(1),
                ..Default::default()
            },
        ] {
            assert_eq!(search(&db, filter)?, json!([]));
        }
        Ok(())
    }
}
