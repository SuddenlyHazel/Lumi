//! Owner controls resolve a publication through its draft. A status read never
//! starts a machine, touches its idle clock, or opens a service connection.
use super::*;
use crate::store::publications::Publication;

const CHANGED: ProjectError =
    ProjectError::Conflict("Services changed. Reopen Services to refresh.");

impl Publication {
    // A new publish can reuse both the machine ID and the draft version.
    pub(super) fn tag(&self) -> String {
        format!("{}-{:x}", self.id, self.published_at.to_bits())
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum ServiceAction {
    KeepRunning {
        release: String,
        enabled: bool,
    },
    Retry {
        release: Option<String>,
        generation: String,
        name: String,
    },
}

// Only expose fields from the job protocol. Guest data is untrusted.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum State {
    Starting,
    Running,
    Listening,
    Exited,
    Retrying,
    Failed,
    Finished,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Reason {
    Timeout,
    Lost,
    Exit,
    Launch,
}

#[derive(Deserialize, Serialize)]
struct Event {
    at: u64,
    state: State,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Job {
    name: String,
    supervised: bool,
    state: State,
    retries: u8,
    retry_in: Option<f64>,
    reason: Option<Reason>,
    exit_code: Option<i32>,
    port: Option<u16>,
    events: Vec<Event>,
}

#[derive(Deserialize, Serialize)]
struct Report {
    generation: String,
    web: bool,
    jobs: Vec<Job>,
}

fn valid_name(name: &str) -> bool {
    crate::services::name(name) && name.len() <= 63
}

fn parse_report(bytes: &[u8]) -> Result<Report> {
    let data: Value = serde_json::from_slice(bytes)?;
    ensure!(data.get("conflict") != Some(&Value::Bool(true)), CHANGED);
    let report: Report = serde_json::from_value(data)?;
    ensure!(
        report.generation.len() == 32
            && report.generation.bytes().all(|b| b.is_ascii_hexdigit())
            && report.jobs.len() <= 128
            && report.jobs.iter().enumerate().all(|(i, j)| {
                j.events.len() <= 5
                    && if j.supervised {
                        valid_name(&j.name)
                    } else {
                        j.name == format!("Job {}", i + 1)
                    }
            }),
        "Invalid service status"
    );
    Ok(report)
}

impl Pool {
    pub(crate) async fn services(
        &self,
        project: MachineId,
        published: bool,
        action: Option<ServiceAction>,
    ) -> Result<Value> {
        let unit = if published {
            let Some(app) = self
                .storage(move |db| db.publication(project))
                .await?
                .filter(|app| app.active)
            else {
                ensure!(action.is_none(), CHANGED);
                return Ok(Value::Null);
            };
            self.publication_unit(app.id).await?
        } else {
            self.unit(project).await?
        };
        let mut live = tokio::time::timeout(Duration::from_secs(3), unit.state.lock())
            .await
            .context(ProjectError::Unavailable(
                "The app is busy. Check services again shortly.",
            ))?;
        self.ensure_open()?;
        let release = if published {
            let current = self
                .storage(move |db| db.publication(project))
                .await?
                .filter(|p| p.active && p.id == unit.id)
                .context(CHANGED)?;
            Some(current.tag())
        } else {
            None
        };

        let retry = match action {
            Some(ServiceAction::KeepRunning {
                release: expected,
                enabled,
            }) => {
                ensure!(release.as_ref() == Some(&expected), CHANGED);
                self.set_always(&unit, &mut live, enabled).await?;
                None
            }
            Some(ServiceAction::Retry {
                release: expected,
                generation,
                name,
            }) => {
                ensure!(live.running.is_some() && expected == release, CHANGED);
                ensure!(
                    valid_name(&name)
                        && generation.len() == 32
                        && generation.bytes().all(|b| b.is_ascii_hexdigit()),
                    ProjectError::BadRequest("Invalid job.")
                );
                Some(json!({"generation":generation,"name":name}))
            }
            None => None,
        };
        let report = if live.running.is_some() {
            let required = retry.is_some();
            let root = self.root(unit.id).await?;
            // Include connecting the worker in the bound, even if the guest
            // never reaches the inner three-second exec timeout.
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                invoke(
                    root,
                    unit.id,
                    Operation::Services,
                    Some(retry.unwrap_or(Value::Null)),
                ),
            )
            .await
            .context(ProjectError::Unavailable("Service status unavailable."))
            .and_then(|reply| reply)
            .and_then(|bytes| parse_report(&bytes));
            if required { Some(result?) } else { result.ok() }
        } else {
            None
        };
        Ok(
            json!({"state":live.state(&unit,self.0.idle),"alwaysOn":live.prefs.always,
            "release":release,"report":report}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{App, Brief, Starter};

    #[test]
    fn job_reports_filter_guest_output_and_reject_stale_actions() -> Result<()> {
        let mut data = json!({"generation":"a".repeat(32),"web":true,"jobs":[{
            "name":"broker","state":"failed","supervised":true,"retries":3,
            "events":[{"at":1,"state":"failed","raw":"secret"}],"command":"secret"
        }]});
        let report = parse_report(&serde_json::to_vec(&data)?)?;
        assert!(!serde_json::to_string(&report)?.contains("secret"));
        data["jobs"][0]["name"] = json!("broker private command");
        assert!(parse_report(&serde_json::to_vec(&data)?).is_err());
        assert!(parse_report(br#"{"conflict":true}"#).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn only_active_pinned_releases_reserve_capacity_at_startup() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        let p = db.create_for(
            Brief {
                title: "Meter".into(),
                description: String::new(),
                starter: Starter::Blank,
            },
            "alice",
        )?;
        let id = p.id;
        let p = db
            .finish_turn(
                p,
                &App {
                    ready: true,
                    commit: Some("a".repeat(40)),
                    ..Default::default()
                },
            )?
            .unwrap();
        let dest = MachineId::ephemeral();
        let app = db.save_publication(id, p.revision, "alice", dest, 1, &"b".repeat(40), true)?;
        let pool = Pool::new(db.clone(), Default::default()).with_limit(Some(1))?;
        let prefs = Preferences {
            always: true,
            wakeable: true,
            ..Default::default()
        };
        pool.persist(dest, prefs).await?;
        assert_eq!(pool.load_units().await?, vec![dest]);
        let published = pool.publication_unit(dest).await?;
        let before = *published.used.lock().unwrap();
        let read = pool.services(id, true, None).await?;
        assert_eq!(read["state"], "suspended");
        assert_eq!(read["release"], app.tag());
        assert_eq!(before, *published.used.lock().unwrap());
        assert_eq!(pool.sample().await.reserved, 0);
        pool.persist(id, prefs).await?;
        assert!(
            pool.launch()
                .await
                .unwrap_err()
                .to_string()
                .contains("exceed")
        );
        let change = ServiceAction::KeepRunning {
            release: "old".into(),
            enabled: false,
        };
        assert!(pool.services(id, true, Some(change)).await.is_err());
        assert!(published.state.lock().await.prefs.always);
        db.unpublish(id, p.revision, "alice")?;
        assert_eq!(pool.services(id, true, None).await?, Value::Null);
        let fresh = Pool::new(db, Default::default());
        assert_eq!(fresh.load_units().await?, vec![id]);
        Ok(())
    }
}
