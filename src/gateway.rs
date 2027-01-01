//! Pi supplies the transcript. Credentials, request policy and provider-internal events stay on the host.
use crate::prelude::*;
use crate::usage::Meter;
use reqwest::{Client, StatusCode};
use secrecy::{ExposeSecret, SecretString};
use std::{
    collections::HashMap,
    env, fs,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::io::AsyncWrite;
use tracing::{Span, field::Empty};

mod decoder;
use decoder::{Decoder, Event};

fn credential() -> Option<SecretString> {
    let raw = env::var("OPENAI_API_KEY").ok().or_else(|| {
        let file = env::var_os("LUMI_OPENAI_KEY_FILE")
            .map(PathBuf::from)
            .or_else(|| {
                Some(PathBuf::from(env::var_os("HOME")?).join(".config/lumi/openai-key"))
            })?;
        fs::read_to_string(file).ok()
    })?;
    let key = raw.trim();
    (!key.is_empty()).then(|| SecretString::from(key))
}

pub fn model() -> String {
    env::var("LUMI_OPENAI_MODEL").unwrap_or_else(|_| "gpt-6.3-astra".to_owned())
}

pub fn status() -> Value {
    let reason = if credential().is_none() {
        Some("Add an OpenAI key on this server to start building.")
    } else if smolvm::platform::linux::check_kvm_available().is_err() {
        Some("Lumi needs access to KVM on this server to run the coding agent.")
    } else {
        None
    };
    json!({"ready":reason.is_none(),"reason":reason,"model":model()})
}

// Only inline text and images may cross the provider boundary. In particular,
// never let a guest resolve URLs or stored files with the host's credentials.
fn check_content(content: &Value, assistant: bool) -> bool {
    content.is_string()
        || content.as_array().is_some_and(|parts| {
            parts.iter().all(|part| {
                if assistant {
                    return part["type"] == "output_text"
                        && part["text"].is_string()
                        && part["annotations"].as_array().is_some_and(Vec::is_empty);
                }
                match part["type"].as_str() {
                    Some("input_text") => part["text"].is_string(),
                    Some("input_image") => {
                        part.get("file_id").is_none()
                            && part["image_url"].as_str().is_some_and(|url| {
                                ["png", "jpeg", "gif", "webp"].iter().any(|ext| {
                                    url.starts_with(&format!("data:image/{ext};base64,"))
                                })
                            })
                    }
                    _ => false,
                }
            })
        })
}

fn prepare(mut params: Value) -> Result<Value> {
    // A malformed guest frame must take the normal turn failure path so
    // the host closes the relay and the guest rolls back the pending edit.
    let fields = params.as_object_mut().context("Invalid model request.")?;
    let tools = fields.remove("tools").unwrap_or_else(|| json!([]));
    ensure!(
        tools
            .as_array()
            .is_some_and(|a| a.iter().all(|tool| tool["type"] == "function")),
        "Unsupported tool requested."
    );
    let mut input = fields.remove("input").context("Missing Pi messages.")?;
    for item in input.as_array_mut().context("Missing Pi messages.")? {
        let obj = item.as_object_mut().context("Invalid Pi message.")?;
        // Replay actual contents, never reference provider-side state.
        obj.remove("id");
        let valid = match item["type"].as_str() {
            Some("function_call_output") => {
                item["call_id"].is_string() && check_content(&item["output"], false)
            }
            Some("function_call") => {
                item["name"].is_string()
                    && item["arguments"].is_string()
                    && item["call_id"].is_string()
            }
            None | Some("message") => {
                matches!(
                    item["role"].as_str(),
                    Some("developer" | "user" | "assistant" | "system")
                ) && check_content(&item["content"], item["role"] == "assistant")
            }
            _ => false,
        };
        ensure!(valid, "Unsupported Pi message.");
    }
    Ok(json!({
        "model":model(),"store":false,"stream":true,"input":input,"tools":tools,
        "reasoning":{"effort":env::var("LUMI_REASONING_EFFORT").unwrap_or_else(|_|"medium".to_owned())}
    }))
}

pub struct Gateway {
    client: Client,
    key: SecretString,
    meter: Meter,
    calls: HostCalls,
}

enum HostCall {
    Install(crate::vm::Packages),
    TestDeployment,
}

/// Bind the privileged action to the provider's final tool arguments. The
/// guest can redeem a call once, only in this turn and before the next request.
#[derive(Default)]
struct HostCalls(HashMap<String, HostCall>);

impl HostCalls {
    fn observe(&mut self, event: &Value) {
        let item = &event["item"];
        if event["type"] == "response.output_item.done"
            && item["type"] == "function_call"
            && let Some(id) = item["call_id"].as_str()
            && (1..=256).contains(&id.len())
            && let Some(raw) = item["arguments"].as_str()
            && raw.len() <= 4096
        {
            let call = match item["name"].as_str() {
                Some("install_packages") => serde_json::from_str(raw).ok().map(HostCall::Install),
                Some("test_deployment")
                    if serde_json::from_str::<Value>(raw).is_ok_and(|args| args == json!({})) =>
                {
                    Some(HostCall::TestDeployment)
                }
                _ => None,
            };
            if let Some(call) = call {
                self.0.insert(id.to_owned(), call);
            }
        }
    }
}

// A turn can drop a model future while waiting for headers or a stream chunk.
// Keep one completion event even in that case, without recording the payload.
struct RequestLog {
    started: Instant,
    outcome: &'static str,
}

impl Drop for RequestLog {
    fn drop(&mut self) {
        let duration_ms = self.started.elapsed().as_millis() as u64;
        let outcome = self.outcome;
        if matches!(outcome, "completed" | "cancelled") {
            tracing::info!(outcome, duration_ms, "Model request finished");
        } else {
            Span::current().record("otel.status_code", "ERROR");
            tracing::warn!(outcome, duration_ms, "Model request finished");
        }
    }
}

impl Gateway {
    pub fn take_install(&mut self, id: &str) -> Option<crate::vm::Packages> {
        match self.calls.0.remove(id) {
            Some(HostCall::Install(packages)) => Some(packages),
            _ => None,
        }
    }

    pub fn take_test_deployment(&mut self, id: &str) -> bool {
        matches!(self.calls.0.remove(id), Some(HostCall::TestDeployment))
    }

    fn endpoint(&self) -> Result<reqwest::Url> {
        // Offline integration tests drive the real Pi transport from loopback.
        // Never forward a configured provider credential to the fixture.
        #[cfg(debug_assertions)]
        if self.key.expose_secret() == "lumi-test-only" {
            let url = reqwest::Url::parse(&env::var("LUMI_TEST_RESPONSES_URL")?)?;
            ensure!(
                url.scheme() == "http" && url.host_str() == Some("127.0.0.1"),
                "Test model server must be local."
            );
            return Ok(url);
        }
        Ok(reqwest::Url::parse("https://api.openai.com/v1/responses")?)
    }

    pub fn new(site: Workspace, user_id: String, project: MachineId) -> Result<Self> {
        Ok(Self {
            meter: Meter::new(site, user_id, project),
            calls: HostCalls::default(),
            key: credential().context("Add an OpenAI key on this server to start building.")?,
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_mins(5))
                .build()
                .context("Could not start the model connection.")?,
        })
    }

    #[tracing::instrument(name = "model.request", skip_all, fields(
        otel.kind = "client", provider = "openai", request_index = request_index,
        http_status = Empty, headers_ms = Empty,
        input_tokens = Empty, cached_tokens = Empty, output_tokens = Empty,
        reasoning_tokens = Empty, otel.status_code = Empty,
    ))]
    pub async fn respond(
        &mut self,
        params: Value,
        io: &mut (impl AsyncWrite + Unpin),
        id: &Value,
        request_index: u64,
    ) -> Result<Value> {
        self.calls.0.clear();
        let mut log = RequestLog {
            started: Instant::now(),
            outcome: "cancelled",
        };
        tracing::debug!("Model request started");
        let body = prepare(params).inspect_err(|_| log.outcome = "invalid_request")?;
        let response = match self
            .client
            .post(self.endpoint()?)
            .bearer_auth(self.key.expose_secret())
            .json(&body)
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                log.outcome = if err.is_timeout() {
                    "timeout"
                } else {
                    "connection_failed"
                };
                return Ok(json!({"status":502,"error":"Could not reach OpenAI."}));
            }
        };
        let status = response.status();
        Span::current()
            .record("http_status", status.as_u16())
            .record("headers_ms", log.started.elapsed().as_millis() as u64);
        if !status.is_success() {
            log.outcome = "rejected";
            let message = match status {
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    "OpenAI denied access. Check the server key and model."
                }
                StatusCode::TOO_MANY_REQUESTS => {
                    "OpenAI is rate limiting this key or its quota is exhausted."
                }
                _ => "OpenAI could not complete this request. Check the model settings.",
            };
            return Ok(json!({"status":status.as_u16(),"error":message}));
        }
        self.relay(
            response,
            body["model"].as_str().unwrap_or_default(),
            io,
            id,
            &mut log,
        )
        .await
    }

    async fn relay(
        &mut self,
        mut response: reqwest::Response,
        model: &str,
        io: &mut (impl AsyncWrite + Unpin),
        id: &Value,
        log: &mut RequestLog,
    ) -> Result<Value> {
        let mut request = self.meter.begin(model).await;
        let mut decoder = Decoder::default();
        let mut calls = HostCalls::default();
        loop {
            let bytes = match response.chunk().await {
                Ok(Some(bytes)) => bytes,
                end => {
                    log.outcome = if end.is_err_and(|err| err.is_timeout()) {
                        "timeout"
                    } else {
                        "interrupted"
                    };
                    break;
                }
            };
            for event in decoder.push(&bytes) {
                let event = match event {
                    Ok(event) => event,
                    Err(decoder::DecodeError::Oversized) => {
                        log.outcome = "oversized_event";
                        bail!("OpenAI returned an oversized event.");
                    }
                    Err(decoder::DecodeError::Invalid) => {
                        log.outcome = "invalid_event";
                        bail!("OpenAI returned an invalid event.");
                    }
                };
                if let Some(response) = event.response()
                    && let Some(request) = request.take()
                {
                    request.finish(response).await;
                }
                let done = matches!(event, Event::Completed(_));
                let event = event.into_public().map_err(|outcome| {
                    log.outcome = outcome;
                    anyhow::anyhow!("OpenAI stopped before finishing the response.")
                })?;
                calls.observe(&event);
                crate::agent::send(
                    io,
                    json!({"jsonrpc":"2.0","method":"_lumi/event",
                        "params":{"id":id,"event":event}}),
                )
                .await
                .inspect_err(|_| log.outcome = "relay_failed")?;
                if done {
                    self.calls = calls;
                    log.outcome = "completed";
                    return Ok(json!({"status":200}));
                }
            }
        }
        Ok(json!({"status":502,"error":"OpenAI’s response was interrupted."}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Gateway {
        pub(crate) fn fixture(site: Workspace) -> Self {
            Self {
                client: Client::new(),
                key: SecretString::from("lumi-test-only"),
                meter: Meter::new(site, "private-user".into(), MachineId::ephemeral()),
                calls: HostCalls::default(),
            }
        }
    }

    #[tokio::test]
    async fn invalid_model_request_logs_only_safe_metadata() -> Result<()> {
        use tracing::instrument::WithSubscriber;

        let dir = tempfile::tempdir()?;
        let file = dir.path().join("trace");
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(fs::File::create(&file)?))
            .finish();
        let mut gateway = Gateway::fixture(Workspace::open(dir.path())?);
        // Rejected before making a network request.
        let result = gateway
            .respond(
                json!({"input":[{"role":"user","content":"private-prompt"}],
                   "tools":[{"type":"invalid","name":"private-tool"}]}),
                &mut tokio::io::sink(),
                &json!("private-call"),
                3,
            )
            .with_subscriber(subscriber)
            .await;
        assert!(result.is_err());
        let log = fs::read_to_string(file)?;
        assert!(log.contains("model.request") && log.contains("request_index=3"));
        assert!(log.contains("invalid_request") && log.contains("duration_ms="));
        assert!(!log.contains("private-"));
        Ok(())
    }

    #[tokio::test]
    async fn only_a_completed_model_call_authorizes_one_host_action() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut gateway = Gateway::fixture(Workspace::open(dir.path())?);
        let args = json!({"packages":["lua5.4","liblua5.4-dev"]});
        let event = |kind, name, id, arguments: &Value| {
            let event = json!({"type":kind,"item":{"type":"function_call","name":name,
                "call_id":id,"arguments":arguments.to_string()}});
            format!("data: {event}\n\n")
        };
        let done = "response.output_item.done";
        let mut body = event(done, "install_packages", "ok", &args);
        body += &event(done, "test_deployment", "check", &json!({}));
        body += &event(
            done,
            "test_deployment",
            "override",
            &json!({"network": true}),
        );
        body += &event(done, "test_deployment", "test-as-install", &json!({}));
        body += &event(done, "install_packages", "install-as-test", &args);
        body += &event(done, "bash", "wrong", &args);
        body += &event(
            "response.output_item.added",
            "install_packages",
            "partial",
            &args,
        );
        body += &event(
            done,
            "install_packages",
            "options",
            &json!({"packages":["--help"]}),
        );
        for completed in [false, true] {
            if completed {
                body += "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n";
            }
            let mut log = RequestLog {
                started: Instant::now(),
                outcome: "cancelled",
            };
            gateway
                .relay(
                    axum::http::Response::new(body.clone()).into(),
                    "test",
                    &mut tokio::io::sink(),
                    &json!(1),
                    &mut log,
                )
                .await?;
            for rejected in ["unknown", "wrong", "partial", "options"] {
                assert!(gateway.take_install(rejected).is_none());
            }
            assert!(gateway.take_install("test-as-install").is_none());
            assert!(!gateway.take_test_deployment("install-as-test"));
            assert!(!gateway.take_test_deployment("override"));
            assert_eq!(gateway.take_test_deployment("check"), completed);
            assert!(!gateway.take_test_deployment("check"));
            let packages = gateway.take_install("ok");
            assert_eq!(packages.is_some(), completed);
            if let Some(packages) = packages {
                assert_eq!(json!(packages), args);
                assert!(gateway.take_install("ok").is_none());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn relay_records_usage_only_for_complete_events() -> Result<()> {
        let event = json!({"type":"response.completed","response":{
            "status":"completed","usage":{"input_tokens":34,"output_tokens":8}
        }});
        let partial = br#"data: {"type":"response.completed""#.to_vec();
        let unterminated = format!("data: {event}").into_bytes();
        let mut complete = unterminated.clone();
        complete.extend_from_slice(b"\n\ndata: \xff\n\n");
        for (body, status, outcome, tokens) in [
            (partial, 502, "interrupted", 0),
            (unterminated, 502, "interrupted", 0),
            (complete, 200, "completed", 42),
        ] {
            let dir = tempfile::tempdir()?;
            let site = Workspace::open(dir.path())?;
            let mut gateway = Gateway::fixture(site.clone());
            let response = axum::http::Response::new(body).into();
            let mut log = RequestLog {
                started: Instant::now(),
                outcome: "cancelled",
            };
            let mut output = Vec::new();
            let result = gateway
                .relay(response, "test", &mut output, &json!(1), &mut log)
                .await?;
            assert_eq!(result["status"], status);
            assert_eq!(log.outcome, outcome);
            assert_eq!(output.is_empty(), status == 502);
            let usage = crate::usage::summary(site, "private-user".into()).await?;
            let totals = &usage["allTime"];
            assert_eq!(totals["requests"], 1);
            assert_eq!(totals["totalTokens"], tokens);
            assert_eq!(totals["missingUsageRequests"], i32::from(status == 502));
        }
        Ok(())
    }

    #[test]
    fn relay_accepts_inline_browser_observations_without_provider_references() -> Result<()> {
        let mut params = json!({"tools":[{"type":"function","name":"browser"}],
            "store":true,"previous_response_id":"ignored","model":"ignored",
            "input":[{"role":"user","content":[{"type":"input_text","text":"Test"}]},
                     {"type":"function_call","id":"fc_a","call_id":"a","name":"browser","arguments":"{}"},
                     {"type":"function_call_output","call_id":"a",
                      "output":[{"type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgo="}]}]});
        let body = prepare(params.clone())?;
        assert_eq!(body["store"], false);
        assert_eq!(body["model"], model());
        assert!(body.get("previous_response_id").is_none());
        assert!(body["input"][1].get("id").is_none());
        params["input"][2]["output"][0]["image_url"] = json!("https://example.org/private.png");
        assert!(prepare(params.clone()).is_err());
        params["input"] = json!([{"type":"item_reference","id":"secret"}]);
        assert!(prepare(params).is_err());
        Ok(())
    }

    #[test]
    fn malformed_guest_params_return_validation_errors() {
        for params in [
            json!([]),
            json!([[], []]),
            json!(true),
            json!(null),
            json!("wrong type"),
            json!(7),
            json!({}),
            json!({"input":false}),
            json!({"input":[null]}),
            json!({"input":[],"tools":{}}),
        ] {
            assert!(prepare(params).is_err());
        }
    }
}
