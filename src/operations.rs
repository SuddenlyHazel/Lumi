//! Admin-only host operations. The collector and event writer run independently
//! of browsers. Reading the dashboard never talks to a guest.
use crate::{auth::User, machines::Pool, prelude::*, project_error::ProjectError};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use rusqlite::params;
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{RwLock, mpsc};

mod history;
mod journal;
mod resources;
mod wakes;
use journal::{Event, Record, audit};
pub(crate) use wakes::Boot;

type Reply = Result<Json<Value>, ProjectError>;
#[derive(Clone, Default)]
pub(crate) struct Board(Arc<RwLock<Value>>);

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn ids(key: &str) -> Vec<String> {
    std::env::var(key)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|v| v.starts_with("oidc-"))
        .map(String::from)
        .collect()
}
pub(crate) fn admin(id: &str) -> bool {
    ids("LUMI_ADMINS").iter().any(|v| v == id)
}
fn private(id: &str) -> bool {
    admin(id) && ids("LUMI_LOG_READERS").iter().any(|v| v == id)
}

static EVENTS: OnceLock<mpsc::Sender<Record>> = OnceLock::new();
pub(crate) fn event(vm: Option<MachineId>, component: &'static str, error: bool, message: String) {
    if let Some(tx) = EVENTS.get() {
        let _ = tx.try_send(Record::Event(Event {
            at: now(),
            vm,
            component,
            error,
            message,
            trace: None,
        }));
    }
}
pub(crate) fn http_failure(vm: Option<MachineId>, id: &str, message: String) {
    if let Some(tx) = EVENTS.get() {
        let _ = tx.try_send(Record::Event(Event {
            at: now(),
            vm,
            component: "http",
            error: true,
            message,
            trace: Some(id.to_owned()),
        }));
    }
}

/// Install the journal before the pool schedules any always-on boots.
pub(crate) fn start_journal(pool: Pool) {
    if !ids("LUMI_ADMINS").is_empty() {
        let (tx, rx) = mpsc::channel(1024);
        let _ = EVENTS.set(tx);
        tokio::spawn(journal::write(pool, rx));
    }
}

pub(crate) async fn flush() {
    let Some(tx) = EVENTS.get() else { return };
    let (done, wait) = tokio::sync::oneshot::channel();
    let drain = async {
        tx.send(Record::Flush(done)).await.ok()?;
        wait.await.ok()
    };
    if !matches!(
        tokio::time::timeout(Duration::from_secs(3), drain).await,
        Ok(Some(()))
    ) {
        tracing::warn!("Could not flush the operations journal");
    }
}

pub(crate) fn start(pool: Pool) -> Result<Board> {
    let board = Board::default();
    if EVENTS.get().is_none() {
        return Ok(board);
    }
    let settings = Arc::new(history::Thresholds::load()?);
    let guest_pool = pool.clone();
    tokio::spawn(async move {
        loop {
            guest_pool.probe_running().await;
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
    });
    let latest = board.clone();
    let config = pool.operations_config();
    tokio::spawn(async move {
        let mut collector = history::Collector::default();
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let Ok(machines) = pool.inventory().await else {
                tracing::warn!("Operations inventory unavailable");
                continue;
            };
            let count = pool.sample().await;

            let view = json!({"config":config,"machines":machines,"running":count.running,"reserved":count.reserved,
                "limit":count.limit,"maximum":count.maximum,"connections":count.active,"drops":count.drops});
            let thresholds = settings.clone();
            let result = pool
                .storage(move |site| {
                    let result = collector.collect(site, view, &thresholds);
                    Ok((collector, result))
                })
                .await;
            let Ok((next, reading)) = result else { break };
            collector = next;
            match reading {
                Ok(data) => *latest.0.write().await = data,
                Err(_) => tracing::warn!("Operations sample unavailable"),
            }
        }
    });
    Ok(board)
}

async fn authorize(
    Extension(user): Extension<User>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    if !admin(&user.id) {
        return Err(StatusCode::FORBIDDEN);
    }
    let mut response = next.run(req).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}

pub(crate) fn router() -> Router<Workspace> {
    Router::new()
        .route("/api/operations", get(overview))
        .route("/api/operations/history", get(history))
        .route("/api/operations/logs", get(journal::logs))
        .route("/api/operations/output/{id}", post(output))
        .route("/api/operations/control", post(control))
        .route_layer(middleware::from_fn(authorize))
}

async fn overview(Extension(board): Extension<Board>, Extension(user): Extension<User>) -> Reply {
    let mut data = board.0.read().await.clone();
    data["private"] = json!(private(&user.id));
    Ok(Json(data))
}

#[derive(Deserialize)]
struct History {
    vm: Option<MachineId>,
    step: i64,
}
async fn history(Extension(pool): Extension<Pool>, Query(q): Query<History>) -> Reply {
    Ok(Json(
        pool.storage(move |site| {
            let vm = q.vm.map(|v| v.to_string()).unwrap_or_default();
            let points = history::series(site, &vm, q.step)?;
            let wakes =
                q.vm.map(|id| wakes::summary(site, id, history::since(q.step)?))
                    .transpose()?;
            let releases = if let Some(id) = q.vm {
                let project = site.connect()?.query_row(
                    "SELECT project FROM network_machines WHERE vm=?1",
                    [id],
                    |r| r.get(0),
                )?;
                site.deployments(project)?
            } else {
                vec![]
            };
            Ok(json!({"points":points,"deployments":releases,"wakes":wakes}))
        })
        .await?,
    ))
}

#[derive(Deserialize)]
struct Output {
    deployment: Option<String>,
}
async fn output(
    Extension(pool): Extension<Pool>,
    Extension(user): Extension<User>,
    Path(id): Path<MachineId>,
    Json(body): Json<Output>,
) -> Result<Json<Value>, StatusCode> {
    if !private(&user.id) {
        return Err(StatusCode::FORBIDDEN);
    }
    let action = if body.deployment.is_some() {
        "Read deployment output"
    } else {
        "Read guest logs"
    };
    audit(&pool, &user.id, Some(id), action, false)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let data = if let Some(attempt) = body.deployment {
        pool.storage(move |site| {
            let project = site.connect()?.query_row(
                "SELECT project FROM network_machines WHERE vm=?1",
                [id],
                |r| r.get(0),
            )?;
            let deployment = site
                .deployment(project, &attempt, true)?
                .context("Missing deployment")?;
            let mut output = json!({});
            for stage in deployment["stages"].as_array().unwrap() {
                output[stage["stage"].as_str().unwrap()] = stage["output"].clone();
            }
            Ok(output)
        })
        .await
    } else {
        pool.guest_logs(id).await
    };
    if data.is_err() {
        audit(&pool, &user.id, Some(id), "Output unavailable", true)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    }
    data.map(Json).map_err(|_| StatusCode::CONFLICT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    boot: Option<String>,
    vm: Option<MachineId>,
    action: String,
    limit: Option<usize>,
    reason: String,
    confirm: bool,
}
async fn control(
    Extension(pool): Extension<Pool>,
    Extension(user): Extension<User>,
    Json(body): Json<Control>,
) -> Reply {
    let reason = body.reason.trim();
    if !body.confirm || reason.is_empty() || reason.len() > 240 || reason.contains(char::is_control)
    {
        return Err(ProjectError::BadRequest("Confirm and give a short reason."));
    }
    let label = match (body.action.as_str(), body.vm, body.limit) {
        ("stop" | "suspend" | "restart", Some(_), None) if body.boot.is_some() => {
            body.action.clone()
        }
        ("capacity", None, Some(limit)) => format!("Set capacity to {limit}"),
        _ => return Err(ProjectError::BadRequest("Invalid action.")),
    };
    let reason = crate::store::deployments::writes::diagnostic(reason, 240).0;
    let outcome = tokio::spawn(async move {
        audit(
            &pool,
            &user.id,
            body.vm,
            &format!("Requested {label} · {reason}"),
            false,
        )
        .await?;
        let result = if let Some(id) = body.vm {
            pool.operator_action(id, &body.action, body.boot.as_deref().unwrap())
                .await
        } else {
            pool.set_capacity(body.limit.unwrap()).await
        };
        let state = if result.is_ok() {
            "Completed"
        } else {
            "Failed"
        };
        audit(
            &pool,
            &user.id,
            body.vm,
            &format!("{state} {label}"),
            result.is_err(),
        )
        .await?;
        result
    })
    .await
    .map_err(|_| ProjectError::Internal)?;
    outcome?;
    Ok(Json(json!({"ok":true})))
}
