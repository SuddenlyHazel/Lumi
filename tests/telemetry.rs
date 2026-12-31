//! Exercise the real subscriber, HTTP middleware and OTLP shutdown flush together.
use anyhow::{Context, Result};
use axum::{Router, body::Bytes, routing::post};
use opentelemetry_proto::tonic::{
    collector::trace::v1::ExportTraceServiceRequest, common::v1::any_value::Value::StringValue,
};
use prost::Message;
use std::{fs, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpListener,
    process::Command,
    sync::mpsc,
};

#[tokio::test]
async fn logs_and_otlp_share_a_private_server_generated_trace() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(20), check_trace()).await?
}

async fn check_trace() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1/traces", listener.local_addr()?);
    let (tx, batches) = mpsc::unbounded_channel();
    let collector = Router::new().route(
        "/v1/traces",
        post(move |body: Bytes| async move { tx.send(body).unwrap() }),
    );
    let receiver = tokio::spawn(async move { axum::serve(listener, collector).await });

    let dir = tempfile::tempdir()?;
    let log = dir.path().join("stderr");
    let mut server = Command::new(env!("CARGO_BIN_EXE_lumi"))
        .args(["serve", "--port", "0", "--data-dir", "."])
        .current_dir(dir.path())
        .env_clear()
        .env("HOME", dir.path())
        .env("RUST_LOG", "trace")
        .env("LUMI_LOG_FORMAT", "json")
        .env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", endpoint)
        .stdout(Stdio::piped())
        .stderr(fs::File::create(&log)?)
        .kill_on_drop(true)
        .spawn()?;
    let mut line = String::new();
    BufReader::new(server.stdout.take().unwrap())
        .read_line(&mut line)
        .await?;
    let base = line
        .trim()
        .strip_prefix("Lumi is ready at ")
        .context("Lumi did not start")?;
    let client = openidconnect::reqwest::Client::builder()
        .no_proxy()
        .build()?;
    let created = client
        .post(format!("{base}/api/projects?code=never-log-query"))
        .header(
            "traceparent",
            "00-11111111111111111111111111111111-2222222222222222-01",
        )
        .header("x-request-id", "never-log-client-id")
        .header("x-trace-id", "never-log-trace-id")
        .header("authorization", "Bearer never-log-key")
        .header("cookie", "session=never-log-cookie")
        .header("content-type", "application/json")
        .body(r#"{"title":"never-log-title","description":"never-log-brief","starter":"blank"}"#)
        .send()
        .await?
        .error_for_status()?;
    let id = created.headers()["x-trace-id"].to_str()?.to_owned();
    let trace = uuid::Uuid::parse_str(&id)?;
    assert_eq!(id, trace.simple().to_string());
    assert!(!trace.is_nil());
    assert_ne!(trace.as_bytes(), &[0x11; 16]);
    let _project: serde_json::Value = serde_json::from_slice(&created.bytes().await?)?;
    #[cfg(feature = "microvm")]
    let turn_id = check_private_requests(&client, base, &_project).await?;
    let missing = client.get(format!("{base}/never-log-path")).send().await?;
    assert_eq!(missing.status(), 404);
    assert_ne!(missing.headers()["x-trace-id"].to_str()?, id);
    missing.bytes().await?;
    drop(client);

    // Graceful shutdown flushes the batch exporter without sleeping for its timer.
    assert!(
        Command::new("/bin/kill")
            .arg("-TERM")
            .arg(server.id().unwrap().to_string())
            .status()
            .await?
            .success()
    );
    assert!(server.wait().await?.success());
    receiver.abort();
    let logs = fs::read_to_string(log)?;
    assert!(!logs.contains("never-log-"));
    for line in logs.lines() {
        serde_json::from_str::<serde_json::Value>(line)?;
    }
    assert!(logs.contains(&id));
    #[cfg(feature = "microvm")]
    assert!(logs.lines().any(|line| {
        line.contains(&turn_id)
            && line.contains("Agent turn finished")
            && line.contains("gateway")
            && line.contains("failed")
    }));

    check_export(batches, trace)
}

#[cfg(feature = "microvm")]
async fn check_private_requests(
    client: &openidconnect::reqwest::Client,
    base: &str,
    project: &serde_json::Value,
) -> Result<String> {
    for (secret, expected) in [("never-log-service-key", 200), ("never-log-bad key", 400)] {
        let body = serde_json::json!({
            "name": if expected == 200 { "DEMO_TOKEN" } else { "OTHER_TOKEN" },
            "host": "never-log-service.example.com",
            "secret": secret,
            "projectId": project["id"]
        });
        let response = client
            .post(format!("{base}/api/connections"))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await?;
        assert_eq!(response.status(), expected);
        assert!(!response.text().await?.contains(secret));
    }
    // A turn starts streaming before a missing provider key is detected.
    // The asynchronous error still belongs to the original HTTP trace.
    let project = project["id"].as_str().unwrap();
    let turn = client
        .post(format!("{base}/api/projects/{project}/agent"))
        .header("content-type", "application/json")
        .body(r#"{"revision":1,"prompt":"never-log-prompt"}"#)
        .send()
        .await?;
    assert_eq!(turn.status(), 200);
    let id = turn.headers()["x-trace-id"].to_str()?.to_owned();
    assert!(turn.text().await?.contains("OpenAI key"));
    Ok(id)
}

fn check_export(mut batches: mpsc::UnboundedReceiver<Bytes>, trace: uuid::Uuid) -> Result<()> {
    let mut spans = Vec::new();
    while let Ok(batch) = batches.try_recv() {
        assert!(!String::from_utf8_lossy(&batch).contains("never-log-"));
        let export = ExportTraceServiceRequest::decode(batch)?;
        spans.extend(
            export
                .resource_spans
                .into_iter()
                .flat_map(|r| r.scope_spans)
                .flat_map(|s| s.spans)
                .filter(|s| s.trace_id.as_slice() == trace.as_bytes()),
        );
    }
    let request = spans
        .iter()
        .find(|s| s.parent_span_id.is_empty())
        .context("OTLP did not export the trace returned by Lumi")?;
    assert!(request.attributes.iter().any(|attr| {
        attr.key == "http.route"
            && matches!(
                attr.value.as_ref().and_then(|v| v.value.as_ref()),
                Some(StringValue(route)) if route == "/api/projects"
            )
    }));
    assert!(
        spans
            .iter()
            .any(|s| s.name == "workspace.database" && s.parent_span_id == request.span_id)
    );
    Ok(())
}
