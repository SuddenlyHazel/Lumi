//! Local diagnostics and optional OTLP traces share the same IDs. Only emit
//! Lumi's own events. HTTP clients and protocol libraries can log payloads.
use anyhow::{Result, bail};
use axum::{
    body::{Body, Bytes, HttpBody},
    extract::{MatchedPath, Request},
    http::{Method, StatusCode},
    middleware::Next,
    response::Response,
};
use http_body::{Frame, SizeHint};
use opentelemetry::trace::{TraceContextExt, TracerProvider};
use opentelemetry_sdk::{
    Resource,
    trace::{Sampler, SdkTracerProvider},
};
use std::{
    env,
    io::IsTerminal,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tracing::{Instrument, Span, field};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{
    EnvFilter,
    filter::{self, FilterExt},
    fmt,
    prelude::*,
};

pub struct Telemetry(SdkTracerProvider);

impl Drop for Telemetry {
    fn drop(&mut self) {
        if self
            .0
            .shutdown_with_timeout(Duration::from_secs(5))
            .is_err()
        {
            tracing::warn!("Could not flush pending traces at shutdown");
        }
    }
}

pub fn init() -> Result<Telemetry> {
    let json = match env::var("LUMI_LOG_FORMAT").as_deref() {
        Ok("json") => true,
        Err(_) | Ok("text") => false,
        _ => bail!("Set LUMI_LOG_FORMAT to text or json."),
    };
    let export = [
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
    ]
    .iter()
    .any(|key| env::var(key).is_ok_and(|s| !s.trim().is_empty()))
        && !env::var("OTEL_SDK_DISABLED").is_ok_and(|s| s.eq_ignore_ascii_case("true"))
        && !env::var("OTEL_TRACES_EXPORTER").is_ok_and(|s| s == "none");
    let provider = SdkTracerProvider::builder()
        .with_resource(Resource::builder_empty().with_service_name("lumi").build());
    let provider = if export {
        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .build()
            .map_err(|_| anyhow::anyhow!("Check the OpenTelemetry HTTP exporter settings."))?;
        provider.with_batch_exporter(exporter)
    } else {
        // Non-recording spans retain correlation IDs without a batch thread.
        provider.with_sampler(Sampler::AlwaysOff)
    }
    .build();
    let traces = tracing_opentelemetry::layer()
        .with_tracer(provider.tracer("lumi"))
        .with_location(false)
        .with_threads(false);
    let logs = fmt::layer().with_writer(std::io::stderr);
    let logs = if json {
        logs.json().with_current_span(false).boxed()
    } else {
        logs.with_ansi(std::io::stderr().is_terminal()).boxed()
    };
    let levels = EnvFilter::try_from_default_env().unwrap_or_else(|_| "lumi=info".into());
    // Keep context on warnings even when routine request logs are disabled.
    let logs = logs.with_filter(levels.or(filter::filter_fn(|meta| meta.is_span())));
    tracing_subscriber::registry()
        .with(filter::filter_fn(|meta| {
            meta.target() == "lumi" || meta.target().starts_with("lumi::")
        }))
        .with(traces)
        .with(logs)
        .try_init()?;
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        otlp = export,
        "Starting Lumi"
    );
    Ok(Telemetry(provider))
}

fn record_id(span: &Span) -> String {
    let context = span.context();
    let current = context.span();
    let id = if current.span_context().is_valid() {
        current.span_context().trace_id().to_string()
    } else {
        // A router can also run without a subscriber, e.g. in a unit test.
        uuid::Uuid::new_v4().simple().to_string()
    };
    span.record("trace_id", &id);
    id
}

pub fn correlate(span: Span) -> Span {
    record_id(&span);
    span
}

pub async fn studio(req: Request, next: Next) -> Response {
    // MatchedPath is the router's template. Never substitute a raw URI, even
    // for unmatched requests or preview assets: it may contain a credential.
    let route = req.extensions().get::<MatchedPath>().cloned();
    let route = route.as_ref().map_or("static", MatchedPath::as_str);
    request(req.method().clone(), route, next.run(req)).await
}

pub async fn request(
    method: Method,
    route: &str,
    serve: impl Future<Output = Response>,
) -> Response {
    let started = Instant::now();
    let method = match method {
        Method::GET
        | Method::POST
        | Method::PUT
        | Method::DELETE
        | Method::PATCH
        | Method::HEAD
        | Method::OPTIONS
        | Method::CONNECT
        | Method::TRACE => method.as_str(),
        _ => "_OTHER",
    };
    let span = tracing::info_span!(
        "http.request",
        otel.name = %format_args!("{method} {route}"),
        otel.kind = "server",
        trace_id = field::Empty,
        http.request.method = method,
        http.route = route,
        http.response.status_code = field::Empty,
        project_id = field::Empty,
    );
    let id = record_id(&span);
    let mut trace = RequestTrace {
        started,
        span,
        status: None,
        quiet: matches!(method, "GET" | "HEAD")
            && matches!(
                route,
                "static" | "app" | "/api/projects/{id}/runtime" | "/api/status" | "/api/session"
            ),
        outcome: "cancelled",
    };
    let mut response = serve.instrument(trace.span.clone()).await;
    let status = response.status();
    trace.status = Some(status);
    #[cfg(feature = "microvm")]
    if status.is_server_error() {
        crate::operations::http_failure(
            response.extensions().get::<crate::MachineId>().copied(),
            &id,
            format!("{method} {route} returned {}", status.as_u16()),
        );
    }
    trace
        .span
        .record("http.response.status_code", status.as_u16());
    // Ignore caller IDs and replace any header supplied by an app.
    response
        .headers_mut()
        .insert("x-trace-id", id.parse().unwrap());
    if response.body().is_end_stream() {
        trace.outcome = "complete";
        return response;
    }
    response.map(|body| Body::new(ObservedBody { body, trace }))
}

// Measure through the final frame of streamed chat, app and SSE responses.
// Never buffer, inspect or change the bytes sent to the browser.
struct ObservedBody {
    body: Body,
    trace: RequestTrace,
}

impl HttpBody for ObservedBody {
    type Data = Bytes;
    type Error = axum::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let frame = Pin::new(&mut self.body).poll_frame(cx);
        match &frame {
            Poll::Ready(Some(Err(_))) => self.trace.outcome = "stream_error",
            Poll::Ready(None) => self.trace.outcome = "complete",
            Poll::Ready(Some(Ok(_))) if self.body.is_end_stream() => {
                self.trace.outcome = "complete"
            }
            _ => {}
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

struct RequestTrace {
    started: Instant,
    span: Span,
    status: Option<StatusCode>,
    quiet: bool,
    outcome: &'static str,
}

impl Drop for RequestTrace {
    fn drop(&mut self) {
        #[cfg(feature = "microvm")]
        crate::monitor::request(self.status, self.started.elapsed());
        let _entered = self.span.enter();
        let duration_ms = self.started.elapsed().as_millis() as u64;
        let outcome = self.outcome;
        if self.status.is_some_and(|s| s.is_server_error()) || outcome == "stream_error" {
            tracing::error!(duration_ms, outcome, "HTTP request failed");
        } else if self.status.is_some_and(|s| s.is_client_error()) {
            tracing::warn!(duration_ms, outcome, "HTTP request rejected");
        } else if self.quiet && duration_ms < 1000 {
            tracing::debug!(duration_ms, outcome, "HTTP request finished");
        } else {
            tracing::info!(duration_ms, outcome, "HTTP request finished");
        }
    }
}
