//! The host selects exactly one project before accepting a tool request.
use crate::{ports::PortRequest, prelude::*};
use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
};
use std::sync::{Arc, Mutex};
use tracing::Instrument;

/// Pi can request an export that it is still writing. Hold those requests
/// on the host until the same turn's accepted service declarations are known.
#[derive(Clone, Default)]
pub(crate) struct Staged(Arc<Mutex<Vec<PortRequest>>>);

impl Staged {
    fn entries(&self) -> Result<std::sync::MutexGuard<'_, Vec<PortRequest>>, &'static str> {
        self.0
            .lock()
            .map_err(|_| "Could not access staged port requests.")
    }

    #[cfg(any(feature = "microvm", test))]
    pub(crate) fn take(&self) -> Result<Vec<PortRequest>> {
        let mut entries = self.entries().map_err(anyhow::Error::msg)?;
        Ok(std::mem::take(&mut *entries))
    }
}

#[derive(Clone)]
struct Tools {
    workspace: Workspace,
    project: MachineId,
    staged: Option<Staged>,
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Deployment {
    /// Deployment ID from list_deployments.
    id: String,
}

impl Tools {
    /// Run SQLite work on the blocking pool with the session's bound project.
    /// Only explicit tool messages are safe to send to the guest.
    async fn with_project(
        &self,
        task: impl FnOnce(&Workspace, MachineId) -> Result<String, &'static str> + Send + 'static,
    ) -> Result<String, String> {
        let workspace = self.workspace.clone();
        let project = self.project;
        let span = tracing::Span::current();
        tokio::task::spawn_blocking(move || span.in_scope(|| task(&workspace, project)))
            .await
            .map_err(|_| "Workspace operation interrupted.")?
            .map_err(String::from)
    }
}

#[tool_router]
impl Tools {
    #[tool(
        description = "Read the current Lumi project title, brief, starter and revision.",
        annotations(read_only_hint = true)
    )]
    async fn project_context(&self) -> Result<String, String> {
        self.with_project(|workspace, id| {
            let project = workspace
                .read(id)
                .map_err(|_| "Cannot read the workspace")?
                .ok_or("Project unavailable")?;
            serde_json::to_string(&project).map_err(|_| "Cannot serialize project")
        })
        .await
    }

    #[tool(
        description = "List this project's recent deployments and tests, newest first, without any log output.",
        annotations(read_only_hint = true)
    )]
    async fn list_deployments(&self) -> Result<String, String> {
        self.with_project(|workspace, project| {
            workspace
                .deployments(project)
                .map(|records| Value::Array(records).to_string())
                .map_err(|_| "Could not read deployments for this project.")
        })
        .await
    }

    #[tool(
        description = "Read one deployment's stages, timings, exit codes and recovery outcome. Published app output is private.",
        annotations(read_only_hint = true)
    )]
    async fn get_deployment(
        &self,
        Parameters(request): Parameters<Deployment>,
    ) -> Result<String, String> {
        self.with_project(move |workspace, project| {
            // Only the studio owner can review and share diagnostic output in chat.
            workspace
                .deployment(project, &request.id, false)
                .map_err(|_| "Could not read this deployment.")?
                .map(|record| record.to_string())
                .ok_or("Deployment unavailable.")
        })
        .await
    }

    /// Read the saved exports for this project's scope. The tool caller
    /// cannot select another owner, project or environment.
    #[tool(
        description = "List the TCP and UDP services this draft can import from other drafts. Returns project, title, service, protocol and provider port without waking any machines.",
        annotations(read_only_hint = true)
    )]
    async fn discover_services(&self) -> Result<String, String> {
        self.with_project(|workspace, project| {
            workspace
                .service_directory(project)
                .map(|services| services.to_string())
                .map_err(|_| "Could not read services for this project")
        })
        .await
    }

    #[tool(
        description = "Request a host port for a published TCP or UDP export. Listen on 0.0.0.0 inside the VM for external clients. The host policy may approve it automatically. Use the service name, protocol and guest port from lumi.json. Explain who needs access. Check list_port_requests for the result.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn request_port(
        &self,
        Parameters(mut request): Parameters<PortRequest>,
    ) -> Result<String, String> {
        request.validate()?;
        let staged = self.staged.clone();
        self.with_project(move |workspace, project| {
            submit_port(workspace, project, staged.as_ref(), request)
        })
        .await
    }

    #[tool(
        description = "List this project's port requests, operator decisions and assigned host addresses. Approval needs a matching publication to accept traffic.",
        annotations(read_only_hint = true)
    )]
    async fn list_port_requests(&self) -> Result<String, String> {
        let staged = self.staged.clone();
        self.with_project(move |workspace, project| {
            let records = workspace
                .port_requests(Some(project), None)
                .map_err(|_| "Could not read port requests.")?;
            let mut result = records
                .iter()
                .map(crate::ports::Record::for_agent)
                .collect::<Vec<_>>();
            if let Some(staged) = staged {
                let entries = staged.entries()?;
                result.extend(entries.iter().map(|r| {
                    json!({
                        "service":r.service,"protocol":r.protocol,"port":r.port,"status":"staged"
                    })
                }));
            }
            Ok(Value::Array(result).to_string())
        })
        .await
    }
}

/// Standalone clients can only request saved exports. A Pi turn may still
/// be writing the service, so defer new requests until the host accepts it.
fn submit_port(
    workspace: &Workspace,
    project: MachineId,
    staged: Option<&Staged>,
    request: PortRequest,
) -> Result<String, &'static str> {
    if workspace
        .owns(project, "local")
        .map_err(|_| "Project unavailable")?
    {
        return Err("Published ports require a signed-in workspace.");
    }
    if staged.is_none()
        && !workspace
            .request_saved_port(project, &request)
            .map_err(|_| "Could not save the port request.")?
    {
        return Err("Save a matching export in lumi.json before requesting this port.");
    }
    let records = workspace
        .port_requests(Some(project), None)
        .map_err(|_| "Could not read port requests.")?;
    if let Some(record) = records.iter().find(|r| r.request.same_export(&request)) {
        return Ok(record.for_agent().to_string());
    }
    let Some(staged) = staged else {
        return Err("Port request unavailable.");
    };
    let mut entries = staged.entries()?;
    if !entries.iter().any(|r| r.same_export(&request)) {
        if entries.len() >= 128 {
            return Err("A project can export at most 128 services.");
        }
        entries.push(request);
    }
    Ok(json!({
        "status": "staged",
        "message": "Save a matching export this turn. The host applies its port policy on save. Check Network for the decision."
    }).to_string())
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

pub async fn serve(workspace: Workspace, project: MachineId) -> Result<()> {
    let site = workspace.clone();
    let known = tokio::task::spawn_blocking(move || site.read(project)).await??;
    ensure!(known.is_some(), "Unknown project");
    let span = crate::telemetry::correlate(tracing::info_span!(
        "mcp.session", project_id = %project, trace_id = tracing::field::Empty
    ));
    run(workspace, project, None, rmcp::transport::stdio())
        .instrument(span)
        .await
}

async fn run(
    workspace: Workspace,
    project: MachineId,
    staged: Option<Staged>,
    io: (
        impl tokio::io::AsyncRead + Unpin + Send + 'static,
        impl tokio::io::AsyncWrite + Unpin + Send + 'static,
    ),
) -> Result<()> {
    tracing::debug!("MCP session started");
    let tools = Tools {
        workspace,
        project,
        staged,
        tool_router: Tools::tool_router(),
    };
    let service = tools.serve(io).await?;
    service.waiting().await?;
    tracing::debug!("MCP session ended");
    Ok(())
}

/// A private, project-bound connection to the same MCP service used by the CLI.
#[cfg(any(test, feature = "microvm"))]
pub fn channel(
    workspace: Workspace,
    project: MachineId,
    staged: Option<Staged>,
) -> tokio::io::DuplexStream {
    let (host, client) = tokio::io::duplex(65536);
    tokio::spawn(run(workspace, project, staged, tokio::io::split(host)).in_current_span());
    client
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{App, Brief, Starter, TurnEvidence};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn deployment_tools_return_only_this_drafts_metadata() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = Workspace::open(directory.path())?;
        let create = |owner: &str| -> Result<_> {
            let project = workspace.create_for(
                Brief {
                    title: "Weather".into(),
                    description: String::new(),
                    starter: Starter::Blank,
                },
                owner,
            )?;
            let project = workspace
                .finish_turn(
                    project,
                    &App {
                        ready: true,
                        commit: Some("a".repeat(40)),
                        ..Default::default()
                    },
                )?
                .unwrap();
            let id = workspace.start_deployment(
                project.id,
                project.revision,
                1,
                &"a".repeat(40),
                "publish",
            )?;
            workspace.record_stage(project.id, &id, "start", "running", None, None, None)?;
            workspace.record_stage(
                project.id,
                &id,
                "start",
                "failed",
                None,
                Some(7),
                Some("private app output"),
            )?;
            workspace.finish_deployment(project.id, &id, "failed", "unpublished", None)?;
            Ok((project.id, id))
        };
        let (project, id) = create("alice")?;
        let (other, hidden) = create("bob")?;
        let tools = Tools {
            workspace,
            project,
            staged: None,
            tool_router: Tools::tool_router(),
        };
        let owner = tools.workspace.deployment(project, &id, true)?.unwrap();
        assert_eq!(owner["stages"][0]["output"], "private app output");
        let listing = tools.list_deployments().await.unwrap();
        assert!(!listing.contains("private app output"));
        assert!(!listing.contains(&hidden));
        let records: Vec<Value> = serde_json::from_str(&listing)?;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["id"], id);
        let detail = tools
            .get_deployment(Parameters(Deployment { id: id.clone() }))
            .await
            .unwrap();
        let record: Value = serde_json::from_str(&detail)?;
        assert_eq!(record["stages"][0]["exitCode"], 7);
        assert!(record["stages"][0].get("output").is_none());
        assert!(!detail.contains("private app output"));
        assert!(
            tools
                .get_deployment(Parameters(Deployment { id: hidden }))
                .await
                .is_err()
        );
        for forged in [
            json!({"id":id,"project":other}),
            json!({"id":id,"includeOutput":true}),
        ] {
            assert!(serde_json::from_value::<Deployment>(forged).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn discovery_uses_the_project_bound_to_the_channel() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = Workspace::open(directory.path())?;
        let create = |owner: &str, title: &str| -> Result<MachineId> {
            let project = workspace.create_for(
                Brief {
                    title: title.into(),
                    description: "Private brief".into(),
                    starter: Starter::Blank,
                },
                owner,
            )?;
            let id = project.id;
            let mut app = App {
                ready: true,
                commit: Some("a".repeat(40)),
                ..Default::default()
            };
            let evidence = TurnEvidence {
                services: serde_json::from_value(json!({
                    "exports":{"forecast":{"protocol":"tcp","port":9000}}
                }))?,
                ..Default::default()
            };
            workspace.save_turn(project, &mut app, evidence)?.unwrap();
            Ok(id)
        };
        let caller = create("alice", "Dashboard")?;
        let weather = create("alice", "Weather")?;
        let private = create("bob", "Secret")?;
        let (reader, mut writer) = tokio::io::split(channel(workspace, caller, None));
        let mut lines = BufReader::new(reader).lines();
        for message in [
            json!({"jsonrpc":"2.0","method":"initialize","id":1,"params":{
                "protocolVersion":"2025-06-18","capabilities":{},
                "clientInfo":{"name":"lumi-pi","version":"1"}
            }}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}),
            json!({"jsonrpc":"2.0","method":"tools/call","id":"lookup","params":{
                "name":"discover_services","arguments":{}
            }}),
        ] {
            writer.write_all(format!("{message}\n").as_bytes()).await?;
        }
        let initialized: Value = serde_json::from_str(&lines.next_line().await?.unwrap())?;
        assert_eq!(initialized["id"], 1);
        let reply: Value = serde_json::from_str(&lines.next_line().await?.unwrap())?;
        assert_eq!(reply["id"], "lookup");
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        let visible = json!([{
            "project":weather,"title":"Weather","service":"forecast","protocol":"tcp","port":9000
        }]);
        assert_eq!(serde_json::from_str::<Value>(text)?, visible);

        let context = json!({"jsonrpc":"2.0","method":"tools/call","id":"context","params":{
            "name":"project_context","arguments":{}
        }});
        writer.write_all(format!("{context}\n").as_bytes()).await?;
        let reply: Value = serde_json::from_str(&lines.next_line().await?.unwrap())?;
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        let project: crate::store::Project = serde_json::from_str(text)?;
        assert_eq!(project.id, caller);
        assert_eq!(project.brief.title, "Dashboard");

        // A forged argument must never switch the channel to another project.
        let forged = json!({"jsonrpc":"2.0","method":"tools/call","id":"forged","params":{
            "name":"discover_services","arguments":{"project":private}
        }});
        writer.write_all(format!("{forged}\n").as_bytes()).await?;
        let reply: Value = serde_json::from_str(&lines.next_line().await?.unwrap())?;
        assert_eq!(reply["id"], "forged");
        if let Some(text) = reply["result"]["content"][0]["text"].as_str() {
            assert_eq!(serde_json::from_str::<Value>(text)?, visible);
        }
        Ok(())
    }

    #[tokio::test]
    async fn requests_are_project_bound_and_saved_only_with_the_matching_export() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let site = Workspace::open(directory.path())?;
        let create = |owner: &str| {
            site.create_for(
                Brief {
                    title: "Weather".into(),
                    description: String::new(),
                    starter: Starter::Blank,
                },
                owner,
            )
        };
        let project = create("alice")?;
        let id = project.id;
        let other = create("bob")?.id;
        let args = json!({"service":"forecast","protocol":"udp","port":9000,"reason":" Connect sensors. "});
        let request: PortRequest = serde_json::from_value(args.clone())?;
        assert!(
            submit_port(
                &site,
                create("local")?.id,
                Some(&Staged::default()),
                request.clone()
            )
            .is_err()
        );
        assert_eq!(
            submit_port(&site, id, None, request.clone()),
            Err("Save a matching export in lumi.json before requesting this port.")
        );

        let staged = Staged::default();
        let io = channel(site.clone(), id, Some(staged.clone()));
        let (reader, mut writer) = tokio::io::split(io);
        let mut lines = BufReader::new(reader).lines();
        for message in [
            json!({"jsonrpc":"2.0","method":"initialize","id":1,"params":{
                "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}
            }}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}),
            json!({"jsonrpc":"2.0","method":"tools/list","id":2,"params":{}}),
        ] {
            writer.write_all(format!("{message}\n").as_bytes()).await?;
        }
        let _ = lines.next_line().await?.unwrap();
        let tools: Value = serde_json::from_str(&lines.next_line().await?.unwrap())?;
        let tool = tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "request_port")
            .unwrap();
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        assert_eq!(
            tool["inputSchema"]["properties"].as_object().unwrap().len(),
            4
        );
        for (field, value) in [
            ("project", json!(other)),
            ("listen", json!("127.0.0.1:9000")),
            ("status", json!("approved")),
            ("service", json!("../x")),
            ("protocol", json!("http")),
            ("port", json!(80)),
            ("port", json!(8080)),
            ("port", json!(40587)),
            ("reason", json!("   ")),
            ("reason", json!("x".repeat(501))),
            ("reason", json!("two\nlines")),
            ("reason", args["reason"].clone()),
        ] {
            let mut input = args.clone();
            input[field] = value;
            let call = json!({"jsonrpc":"2.0","method":"tools/call","id":3,
                "params":{"name":"request_port","arguments":input}});
            writer.write_all(format!("{call}\n").as_bytes()).await?;
            let result: Value = serde_json::from_str(&lines.next_line().await?.unwrap())?;
            if input == args {
                assert!(
                    result["result"]["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .contains("staged")
                );
            } else {
                assert!(
                    result.get("error").is_some() || result["result"]["isError"] == true,
                    "{result}"
                );
            }
        }
        assert!(site.port_requests(None, None)?.is_empty());
        let mut ports = staged.take()?;
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].reason, "Connect sensors.");
        ports.push(PortRequest {
            port: 9001,
            ..request.clone()
        });
        let mut app = App {
            commit: Some("a".repeat(40)),
            ready: true,
            ..Default::default()
        };
        let evidence = TurnEvidence {
            services: serde_json::from_value(
                json!({"exports":{"forecast":{"protocol":"udp","port":9000}}}),
            )?,
            port_requests: ports,
            ..Default::default()
        };
        let current = site
            .save_turn(project.clone(), &mut app, evidence)?
            .unwrap();
        assert_eq!(site.port_requests(None, Some("alice"))?.len(), 1);
        assert!(site.port_requests(None, Some("bob"))?.is_empty());
        assert!(site.port_requests(Some(other), None)?.is_empty());

        // A rejected edit and a chat-only receipt with a fabricated export
        // must both leave the queue unchanged.
        for revision in [project, current] {
            let evidence = TurnEvidence {
                services: serde_json::from_value(
                    json!({"exports":{"forecast":{"protocol":"udp","port":9001}}}),
                )?,
                port_requests: vec![PortRequest {
                    port: 9001,
                    ..request.clone()
                }],
                ..Default::default()
            };
            let saved = site.save_turn(revision.clone(), &mut app, evidence)?;
            assert_eq!(saved.is_some(), revision.revision > 1);
        }
        site.connect()?
            .execute("UPDATE port_requests SET status='denied'", [])?;
        let retry = submit_port(
            &site,
            id,
            None,
            PortRequest {
                reason: "Second attempt.".into(),
                ..request
            },
        )
        .unwrap();
        let reply: Value = serde_json::from_str(&retry)?;
        assert_eq!(reply["status"], "denied");
        assert!(reply.get("owner").is_none());
        let records = site.port_requests(None, None)?;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].request.reason, "Connect sensors.");

        // A storage failure must not be mistaken for a missing export or
        // send SQLite diagnostics to the tool caller.
        site.connect()?.execute_batch(
            "CREATE TRIGGER refuse_request BEFORE INSERT ON port_requests
             BEGIN SELECT RAISE(ABORT, 'private diagnostic'); END;",
        )?;
        assert_eq!(
            submit_port(&site, id, None, records[0].request.clone()),
            Err("Could not save the port request.")
        );
        Ok(())
    }
}
