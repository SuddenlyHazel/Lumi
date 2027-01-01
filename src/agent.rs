//! One durable Pi session per project. A project lease keeps the guest running until its
//! pending Git commit has either been recorded by the host or rolled back.
use crate::prelude::*;
use crate::{
    gateway::Gateway,
    machines::{Edit, Pool},
    mcp,
    project_error::ProjectError,
    store::{App, ConnectionRequest, Message, PiSession, Project, TurnEvidence},
};
use axum::{
    Extension, Json,
    body::Body,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::future::BoxFuture;
use std::{
    convert::Infallible,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::mpsc,
    time::timeout,
};
use tokio_stream::wrappers::ReceiverStream;
use tracing::{Instrument, Span, field::Empty};

mod updates;
use updates::{SessionUpdate, Updates};

type Events = mpsc::Sender<Result<String, Infallible>>;

#[derive(Deserialize)]
pub struct Turn {
    revision: i64,
    prompt: String,
}

async fn emit(tx: &Events, value: Value) -> Result<()> {
    tx.send(Ok(format!("{value}\n")))
        .await
        .context("Browser disconnected.")
}

pub async fn start(
    State(site): State<Workspace>,
    Extension(pool): Extension<Pool>,
    Extension(user): Extension<crate::auth::User>,
    Path(id): Path<MachineId>,
    Json(mut input): Json<Turn>,
) -> Response {
    input.prompt = input.prompt.trim().to_owned();
    if input.prompt.is_empty() {
        return (StatusCode::BAD_REQUEST, "Describe what you want to change.").into_response();
    }
    let (tx, rx) = mpsc::channel(16);
    // The stream starts with HTTP 200 even if the turn subsequently fails.
    // Keep the initiating request as the parent through save and guest cleanup.
    let span = tracing::info_span!("agent.turn", project_id = %id, revision = input.revision,
        model_requests = Empty, tool_calls = Empty, failed_tools = Empty, otel.status_code = Empty);
    let task = async move {
        let started = Instant::now();
        tracing::info!("Agent turn started");
        let mut progress = Progress::default();
        // A disconnected browser cancels the model request, but the host must
        // finish any database transaction and clean up the guest before unlock.
        let result = turn(site, pool, user.id, id, input, &tx, &mut progress).await;
        let span = Span::current();
        span.record("model_requests", progress.model_requests);
        span.record("tool_calls", progress.tool_calls);
        span.record("failed_tools", progress.failed_tools);
        let stage = progress.stage;
        let duration_ms = started.elapsed().as_millis() as u64;
        let event = match result {
            Ok(done) => {
                tracing::info!(outcome = "saved", duration_ms, "Agent turn finished");
                done
            }
            Err(err) => {
                if tx.is_closed() && !progress.timed_out && !matches!(stage, "save" | "close") {
                    tracing::info!(
                        outcome = "cancelled",
                        stage,
                        duration_ms,
                        "Agent turn finished"
                    );
                } else {
                    span.record("otel.status_code", "ERROR");
                    let outcome = if progress.timed_out {
                        "timeout"
                    } else {
                        "failed"
                    };
                    tracing::warn!(outcome, stage, duration_ms, "Agent turn finished");
                }
                // The error can contain guest data. Only the browser receives it.
                json!({"error":err.to_string()})
            }
        };
        if emit(&tx, event).await.is_err() {
            tracing::debug!("Browser disconnected before receiving the result");
        }
    };
    tokio::spawn(task.instrument(span));
    (
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(ReceiverStream::new(rx)),
    )
        .into_response()
}

#[derive(Default)]
struct Progress {
    stage: &'static str,
    timed_out: bool,
    model_requests: u64,
    tool_calls: u64,
    failed_tools: u64,
}

const STALE: &str = "This project changed in another tab. Reopen it before trying again.";
async fn turn(
    site: Workspace,
    pool: Pool,
    user_id: String,
    id: MachineId,
    input: Turn,
    tx: &Events,
    progress: &mut Progress,
) -> Result<Value> {
    progress.stage = "gateway";
    let mut gateway = Gateway::new(site.clone(), user_id.clone(), id)?;
    progress.stage = "workspace";
    emit(tx, json!({"activity":"Opening your project workspace"})).await?;
    let edit = pool.edit(id).await?;
    progress.stage = "read";
    let expected = input.revision;
    let copy = site.clone();
    let (project, app, turns, connections) = tokio::task::spawn_blocking(move || -> Result<_> {
        let p = copy.read(id)?.context("Project unavailable.")?;
        ensure!(p.revision == expected, STALE);
        Ok((
            p,
            copy.app(id)?,
            copy.turns(id, 6)?,
            crate::connections::available(&copy, &user_id, id)?,
        ))
    })
    .await
    .context("Could not read the project.")??;
    ensure!(!tx.is_closed(), "Browser disconnected.");
    progress.stage = "checkpoint";
    emit(tx, json!({"activity":"Saving a checkpoint"})).await?;
    edit.checkpoint(app.commit.as_deref()).await?;
    ensure!(!tx.is_closed(), "Browser disconnected.");
    progress.stage = "launch";
    let mut child = Command::from(edit.command())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("Could not start the coding agent.")?;
    let staged = mcp::Staged::default();
    let mut conn = Session {
        incoming: BufReader::new(
            child
                .stdout
                .take()
                .context("Missing agent output stream.")?,
        ),
        outgoing: child.stdin.take().context("Missing agent input stream.")?,
        mcp: BufReader::new(mcp::channel(site.clone(), id, Some(staged.clone()))),
        tx,
        gateway: &mut gateway,
        workspace: Some((&edit, &pool)),
        pending: None,
    };
    let metadata = json!({"model":crate::gateway::model(),"history":app.history,
        "revision":project.revision,"version":app.version,"commit":app.commit,"turns":turns,
        "connections":connections,"network":edit.network,"installPackages":edit.can_install_packages()});
    let pending = tokio::select! {
        biased;
        _ = tx.closed() => Err(anyhow::anyhow!("Browser disconnected.")),
        result = timeout(Duration::from_mins(30), conn.run(&app, metadata, &input.prompt, progress)) =>
            result.unwrap_or_else(|_| {
                progress.timed_out = true;
                Err(anyhow::anyhow!("The coding agent timed out."))
            }),
    };

    // A completed conversation records whatever is in the live worktree.
    // Only cancellation, transport or storage errors reject the pending save.
    let mut has_port_requests = false;
    let saved = async {
        let mut candidate = pending?;
        ensure!(!tx.is_closed(), "Browser disconnected.");
        progress.stage = "save";
        candidate.ports = staged.take()?;
        has_port_requests = !candidate.ports.is_empty();
        pool.save_edit(&edit, move |site| {
            candidate.save(site, project, app, input.prompt)
        })
        .await
    }
    .await;
    if conn.close(&mut child, saved.is_ok()).await.is_err() {
        tracing::warn!(
            saved = saved.is_ok(),
            "Closing agent relay failed, stopping guest"
        );
        let _ = child.kill().await;
        edit.abort().await;
        if saved.is_ok() {
            progress.stage = "close";
            bail!(
                "Lumi saved the project but the workspace disconnected. Reopen the project to reload it."
            );
        }
    }
    if saved.is_ok() && has_port_requests {
        pool.accept_edit_ports(&edit).await;
    }
    saved
}

/// The guest pins the commit and reports the Pi session position before
/// the host accepts both in the same SQLite transaction.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnReceipt {
    pi: PiSession,
    ready: bool,
    commit: String,
    base_commit: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    warning: Option<String>,
    #[serde(default)]
    services: Value,
}

struct Candidate {
    source: TurnReceipt,
    reply: String,
    activity: Vec<String>,
    requests: Vec<ConnectionRequest>,
    ports: Vec<crate::ports::PortRequest>,
}

impl Candidate {
    fn save(
        self,
        site: &Workspace,
        project: Project,
        mut app: App,
        prompt: String,
    ) -> Result<Value> {
        let TurnReceipt {
            pi,
            ready,
            commit,
            base_commit,
            summary,
            mut warning,
            services,
        } = self.source;
        let services = crate::services::Config::parse(services).unwrap_or_else(|_| {
            warning.get_or_insert_with(|| {
                "Check the imports and exports in lumi.json. Network services are disabled.".into()
            });
            Default::default()
        });
        ensure!(
            !pi.id.is_empty() && !pi.leaf.is_empty(),
            "Pi did not save the session."
        );
        let changed = base_commit != commit;
        app.pi = Some(pi);
        app.ready = ready;
        app.commit = Some(commit);
        app.history.extend([
            Message {
                role: "user".into(),
                content: prompt,
                connection_requests: vec![],
                port_requests: vec![],
            },
            Message {
                role: "assistant".into(),
                content: self.reply,
                connection_requests: self.requests,
                port_requests: vec![],
            },
        ]);
        let requested = self.ports.len();
        let evidence = TurnEvidence {
            port_requests: self.ports,
            services,
            base_commit: Some(base_commit),
            summary: if !summary.trim().is_empty() {
                summary
            } else if changed {
                "Updated project files".into()
            } else {
                "No source changes".into()
            },
            activity: self.activity,
        };
        let saved = site
            .save_turn(project, &mut app, evidence)
            .context("Could not save this turn.")?
            .context(STALE)?;
        tracing::debug!(changed, saved_revision = saved.revision, "Project saved");
        let mut result = json!({"project":saved,"app":app.summary()});
        if requested
            > app
                .history
                .last()
                .map_or(0, |message| message.port_requests.len())
        {
            warning.get_or_insert_with(|| "A port request did not match a saved service. Ask Lumi to check the export in lumi.json.".into());
        }
        if let Some(warning) = warning {
            result["warning"] = json!(warning);
        }
        Ok(result)
    }
}

#[derive(Deserialize)]
#[serde(tag = "method")]
enum Relay {
    #[serde(rename = "_lumi/install_packages")]
    InstallPackages { id: Value, params: String },
    #[serde(rename = "_lumi/test_deployment")]
    TestDeployment { id: Value, params: String },
    #[serde(rename = "_lumi/mcp")]
    Mcp { id: Value, params: Value },
    #[serde(rename = "_lumi/respond")]
    Model { id: Value, params: Value },
    #[serde(rename = "session/update")]
    Update { params: SessionUpdate },
}

struct Session<'a> {
    incoming: BufReader<tokio::process::ChildStdout>,
    outgoing: tokio::process::ChildStdin,
    mcp: BufReader<tokio::io::DuplexStream>,
    tx: &'a Events,
    gateway: &'a mut Gateway,
    workspace: Option<(&'a Edit, &'a Pool)>,
    pending: Option<BoxFuture<'a, Result<Value, ProjectError>>>,
}

async fn read(io: &mut (impl AsyncBufRead + Unpin)) -> Result<Value> {
    let mut line = Vec::new();
    io.take(128 * 1024 * 1024)
        .read_until(b'\n', &mut line)
        .await
        .context("The agent disconnected.")?;
    ensure!(
        !line.is_empty(),
        "The agent stopped unexpectedly. Reopen your project to see its last saved version."
    );
    ensure!(
        line.ends_with(b"\n"),
        "The agent sent an incomplete or oversized message."
    );
    serde_json::from_slice(&line).context("The agent sent an invalid message.")
}

pub(crate) async fn send(io: &mut (impl AsyncWrite + Unpin), value: Value) -> Result<()> {
    let mut line = serde_json::to_vec(&value)?;
    line.push(b'\n');
    io.write_all(&line)
        .await
        .context("The agent disconnected.")?;
    io.flush().await?;
    Ok(())
}

impl<'a> Session<'a> {
    // Keep ownership here so close() can finish the host operation if the
    // browser leaves or the model turn times out during this await.
    async fn work(
        &mut self,
        task: impl Future<Output = Result<Value, ProjectError>> + Send + 'a,
    ) -> Value {
        let result = self.pending.insert(Box::pin(task)).await;
        self.pending = None;
        result.unwrap_or_else(|error| json!({"error":error.to_string()}))
    }

    async fn install_packages(&mut self, call: &str) -> Value {
        let Some((edit, _)) = self
            .workspace
            .filter(|(edit, _)| edit.can_install_packages())
        else {
            return json!({"error":"System packages are unavailable for this draft."});
        };
        let Some(packages) = self.gateway.take_install(call) else {
            return json!({"error":"Use 1–16 distinct, exact Debian package names in a fresh install_packages call."});
        };
        self.work(async move {
            edit.install_packages(packages).await?;
            Ok(json!({"installed":true}))
        })
        .await
    }

    async fn test_deployment(&mut self, call: &str) -> Value {
        if !self.gateway.take_test_deployment(call) {
            return json!({"error":"Use a fresh test_deployment call with no arguments."});
        }
        let Some((edit, pool)) = self.workspace else {
            return json!({"error":"Deployment tests are unavailable for this draft."});
        };
        self.work(async move {
            let result = edit.test_deployment(pool).await?;
            Ok(json!({"deployment":result}))
        })
        .await
    }

    async fn close(mut self, child: &mut Child, commit: bool) -> Result<()> {
        // A browser disconnect cancels run(). Keep the edit lease until
        // the bounded worker finishes, before rollback or another edit.
        if let Some(pending) = self.pending.take() {
            let _ = pending.await;
        }
        timeout(Duration::from_mins(2), async {
            if commit {
                send(
                    &mut self.outgoing,
                    json!({"jsonrpc":"2.0","method":"_lumi/commit"}),
                )
                .await?;
            }
            drop(self.outgoing);
            // A cancelled read can leave an in-flight tool result in the pipe.
            // Drain it so the relay can finish and the guest sees EOF.
            tokio::io::copy(&mut self.incoming, &mut tokio::io::sink()).await?;
            ensure!(
                child.wait().await?.success(),
                "The agent relay exited early."
            );
            Ok(())
        })
        .await?
    }

    async fn open(&mut self, app: &App, progress: &mut Progress) -> Result<String> {
        progress.stage = "initialize";
        send(
            &mut self.outgoing,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":1,"clientCapabilities":{}}}),
        )
        .await?;
        let init = read(&mut self.incoming).await?;
        ensure!(
            init["id"] == 1 && init["result"]["protocolVersion"] == 1,
            "Could not initialize the coding agent."
        );
        progress.stage = "session";
        let mut selection = json!({"cwd":"/workspace","mcpServers":[]});
        let method = if let Some(pi) = &app.pi {
            selection["sessionId"] = json!(pi.id);
            selection["_meta"] = json!({"leaf":pi.leaf});
            "session/load"
        } else {
            "session/new"
        };
        send(
            &mut self.outgoing,
            json!({"jsonrpc":"2.0","id":2,"method":method,
              "params":selection}),
        )
        .await?;
        let session = read(&mut self.incoming).await?;
        let sid = session["result"]["sessionId"]
            .as_str()
            .context("The agent could not open this session.")?;
        ensure!(session["id"] == 2, "Unexpected session reply.");
        tracing::debug!(resumed = app.pi.is_some(), "Agent session opened");
        Ok(sid.to_owned())
    }

    async fn run(
        &mut self,
        app: &App,
        metadata: Value,
        prompt: &str,
        progress: &mut Progress,
    ) -> Result<Candidate> {
        let sid = self.open(app, progress).await?;
        progress.stage = "prompt";
        send(
            &mut self.outgoing,
            json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":sid,"prompt":[{"type":"text","text":prompt}],
            "_meta":metadata}}),
        )
        .await?;
        let mut updates = Updates::default();
        loop {
            progress.stage = "agent";
            let mut event = read(&mut self.incoming).await?;
            if event.get("method").is_none() {
                if event["id"] == 3 && event["error"]["code"] == -32001 {
                    bail!(
                        "Pi couldn't finish the request. {}",
                        event["error"]["message"]
                            .as_str()
                            .unwrap_or("Lumi kept the previous version.")
                    );
                }
                ensure!(
                    event["id"] == 3 && event["result"]["stopReason"] == "end_turn",
                    "The agent stopped before completing this turn."
                );
                progress.stage = "receipt";
                let source = serde_json::from_value(event["result"]["_meta"].take())
                    .context("The agent could not confirm the saved commit.")?;
                return updates.finish(source);
            }
            let relay: Relay =
                serde_json::from_value(event).context("The agent sent an invalid request.")?;
            let (id, result) = match relay {
                Relay::InstallPackages { id, params } => {
                    progress.stage = "packages";
                    (id, self.install_packages(&params).await)
                }
                Relay::TestDeployment { id, params } => {
                    progress.stage = "test_deployment";
                    (id, self.test_deployment(&params).await)
                }
                Relay::Mcp { id, params } => {
                    progress.stage = "mcp";
                    let expects_reply = params.get("id").is_some();
                    send(self.mcp.get_mut(), params).await?;
                    let reply = if expects_reply {
                        read(&mut self.mcp).await?
                    } else {
                        Value::Null
                    };
                    (id, reply)
                }
                Relay::Model { id, params } => {
                    progress.stage = "model";
                    emit(self.tx, json!({"activity":"Working with the model"})).await?;
                    progress.model_requests += 1;
                    let reply = self
                        .gateway
                        .respond(params, &mut self.outgoing, &id, progress.model_requests)
                        .await?;
                    (id, reply)
                }
                Relay::Update { params } => {
                    ensure!(params.session_id == sid, "Unexpected agent session.");
                    if let Some(value) = updates.record(params, progress) {
                        emit(self.tx, value).await?;
                    }
                    continue;
                }
            };
            send(
                &mut self.outgoing,
                json!({"jsonrpc":"2.0","id":id,"result":result}),
            )
            .await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Brief, Starter};

    fn relay<'a>(
        dir: &std::path::Path,
        tx: &'a Events,
        gateway: &'a mut Gateway,
        script: &str,
    ) -> Result<(Child, Session<'a>)> {
        let mut child = Command::new("sh")
            .args(["-ec", script])
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let session = Session {
            incoming: BufReader::new(child.stdout.take().unwrap()),
            outgoing: child.stdin.take().unwrap(),
            mcp: BufReader::new(tokio::io::duplex(64).0),
            tx,
            gateway,
            workspace: None,
            pending: None,
        };
        Ok((child, session))
    }

    #[tokio::test]
    async fn cancelled_turn_finishes_host_work_before_guest_rollback() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut gateway = Gateway::fixture(Workspace::open(dir.path())?);
        let (tx, _rx) = mpsc::channel(4);
        // EOF asks the guest to roll back the draft. By then the worker must
        // have finished using its files and disposed of the temporary VM.
        let (mut child, mut session) = relay(
            dir.path(),
            &tx,
            &mut gateway,
            "if read -r unexpected; then exit 1; fi; test -f cleaned",
        )?;
        let marker = dir.path().join("cleaned");
        tokio::select! {
            biased;
            _ = session.work(async move {
                tokio::task::yield_now().await;
                std::fs::write(marker, "").unwrap();
                Ok(Value::Null)
            }) => panic!("worker should still be running"),
            _ = std::future::ready(()) => {}
        }
        assert!(session.pending.is_some());
        timeout(Duration::from_secs(5), session.close(&mut child, false)).await?
    }

    #[tokio::test]
    async fn malformed_model_call_ends_the_relay_without_committing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut gateway = Gateway::fixture(Workspace::open(dir.path())?);
        let (tx, _rx) = mpsc::channel(4);
        // The guest expects EOF on rejection. An acknowledgement, another
        // request or a killed relay would cause the close assertion to fail.
        let (mut child, mut session) = relay(
            dir.path(),
            &tx,
            &mut gateway,
            r#"
                read -r init
                echo '{"id":1,"result":{"protocolVersion":1}}'
                read -r open
                echo '{"id":2,"result":{"sessionId":"fixture"}}'
                read -r prompt
                echo '{"id":"ungranted","method":"_lumi/install_packages","params":"call_1"}'
                read -r refused
                echo "$refused" | grep -q 'System packages are unavailable'
                echo '{"id":"ungranted","method":"_lumi/test_deployment","params":"call_2"}'
                read -r refused
                echo "$refused" | grep -q 'fresh test_deployment call'
                echo '{"id":"bad","method":"_lumi/respond","params":[]}'
                if read -r unexpected; then exit 1; fi
            "#,
        )?;
        let mut progress = Progress::default();
        timeout(Duration::from_secs(5), async {
            let result = session
                .run(&App::default(), json!({}), "edit", &mut progress)
                .await;
            session.close(&mut child, result.is_ok()).await?;
            let error = result.err().context("The malformed turn was accepted")?;
            assert_eq!(error.to_string(), "Invalid model request.");
            assert_eq!(progress.stage, "model");
            assert_eq!(progress.model_requests, 1);
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }

    #[test]
    fn server_only_project_can_continue_chat_without_changing_its_code_version() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let initial = site.create(Brief {
            title: "Counter".into(),
            description: "".into(),
            starter: Starter::Blank,
        })?;
        let candidate = |base: &str| Candidate {
            source: TurnReceipt {
                pi: PiSession {
                    id: "project".into(),
                    leaf: "accepted".into(),
                },
                ready: true,
                commit: "a".repeat(40),
                base_commit: base.repeat(40),
                summary: String::new(),
                warning: None,
                services: json!({}),
            },
            reply: "Ready".into(),
            activity: vec!["Browser inspect".into()],
            ports: vec![],
            requests: vec![ConnectionRequest {
                name: "EXAMPLE_KEY".into(),
                host: "api.example.com".into(),
            }],
        };
        let saved =
            candidate("0").save(&site, initial.clone(), App::default(), "Build it".into())?;
        assert_eq!(saved["app"]["ready"], true);
        assert_eq!(
            saved["app"]["history"][1]["connectionRequests"][0]["name"],
            "EXAMPLE_KEY"
        );
        assert_eq!(saved["app"]["version"], 1);
        let current = site.read(initial.id)?.unwrap();
        let next = candidate("a").save(
            &site,
            current,
            site.app(initial.id)?,
            "Explain that change".into(),
        )?;
        assert_eq!(next["app"]["version"], 1);
        assert_eq!(next["app"]["history"].as_array().unwrap().len(), 4);
        assert_eq!(
            site.turns(initial.id, 6)?[0]["activity"][0],
            "Browser inspect"
        );
        // A failed launch is still a real edit. Keep its source in History
        // and leave both chat and Undo available for recovery.
        let mut broken = candidate("a");
        broken.source.warning = Some("The server could not start.".into());
        broken.source.commit = "b".repeat(40);
        let recorded = broken.save(
            &site,
            site.read(initial.id)?.unwrap(),
            site.app(initial.id)?,
            "Keep working".into(),
        )?;
        assert_eq!(recorded["app"]["version"], 2);
        assert_eq!(recorded["warning"], "The server could not start.");
        assert_eq!(site.version_commit(initial.id, 2)?.unwrap(), "b".repeat(40));
        let mut stale = candidate("a");
        stale.source.pi.leaf = "rejected".into();
        assert!(
            stale
                .save(&site, initial.clone(), App::default(), "Stale".into())
                .is_err()
        );
        assert_eq!(site.turns(initial.id, 6)?.len(), 3);
        assert_eq!(site.app(initial.id)?.pi.unwrap().leaf, "accepted");
        assert!(next["app"].get("pi").is_none());
        Ok(())
    }
}
