//! The address in the browser stays fixed across guest boots. Only the runtime
//! can supply an upstream socket, never a Host header, URL or guest response.
use crate::auth::{AppAccess, Auth};
use crate::prelude::*;
use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use hyper::{client::conn::http1, upgrade::OnUpgrade};
use hyper_util::rt::TokioIo;
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry_http::HeaderInjector;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use std::{fs, io::Write, net::Ipv4Addr, path::Path, sync::Arc};
use tokio::{
    io::copy_bidirectional,
    net::{TcpListener, TcpStream},
    sync::oneshot,
};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, Span};
use tracing_opentelemetry::OpenTelemetrySpanExt;

#[derive(Clone)]
pub struct Proxy {
    port: u16,
    hosted: Option<Arc<crate::hosting::Hosted>>,
}

pub(crate) trait RuntimeLease: Send + Sync + 'static {
    fn mark_unhealthy(&self);
}

impl Proxy {
    pub fn url(&self, id: MachineId) -> String {
        if let Some(site) = &self.hosted {
            return format!("https://{id}.{}/", site.apps);
        }
        format!("http://{id}.localhost:{}/", self.port)
    }

    pub fn frame_src(&self) -> String {
        if let Some(site) = &self.hosted {
            return format!("https://*.{}", site.apps);
        }
        format!("http://*.localhost:{}", self.port)
    }
}

// A fixed studio port now serves every project. For --port 0, remember the
// chosen port across restarts so browser storage still belongs to the app.
pub async fn bind(root: &Path, port: u16) -> Result<(TcpListener, Option<u16>)> {
    let path = root.join("preview-port");
    let saved = match fs::read_to_string(&path) {
        Ok(text) => {
            let value = text.trim().parse::<u16>().context("Invalid preview-port")?;
            ensure!(value >= 1024, "Invalid preview-port");
            Some(value)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let requested = if port == 0 { saved.unwrap_or(0) } else { port };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, requested))
        .await
        .with_context(|| format!("Cannot bind the workspace port {requested}."))?;
    let actual = listener.local_addr()?.port();
    if requested == 0 {
        let mut file = tempfile::NamedTempFile::new_in(root)?;
        writeln!(file, "{actual}")?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path)?;
    }
    Ok((listener, saved.filter(|&p| p != actual)))
}

// Dispatch by hostname before matching paths. A project can define its own
// /api/projects or /api/status without ever reaching the studio handlers.
pub async fn routes<F, Fut, Guard>(
    studio: Router,
    host_port: u16,
    legacy: Option<u16>,
    auth: Auth,
    stop: CancellationToken,
    resolve: F,
) -> Result<Router>
where
    F: Fn(MachineId) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(u16, Guard)>> + Send,
    Guard: RuntimeLease,
{
    let resolve = Arc::new(resolve);
    let serve = |studio: Router, old_port: Option<u16>| {
        let resolve = resolve.clone();
        let auth = auth.clone();
        let stop = stop.clone();
        Router::new()
            .fallback_service(studio)
            .layer(axum::middleware::from_fn(
                move |mut req: Request, next: axum::middleware::Next| {
                    let resolve = resolve.clone();
                    let auth = auth.clone();
                    let stop = stop.clone();
                    async move {
                        let host = crate::http::authority(&req);
                        let hosted = auth.hosted().cloned();
                        if let Some(site) = &hosted
                            && !host.as_ref().is_some_and(|h| site.accepts(&req, h.as_str()))
                        {
                            // Neither route's request span runs on this early return.
                            return crate::telemetry::request(req.method().clone(), "proxy", async {
                                StatusCode::FORBIDDEN.into_response()
                            })
                            .await;
                        }
                        // SSH and VS Code may map the listener to a different
                        // browser port. This value only selects the browser origin.
                        let port = host.as_ref().and_then(|h| h.port_u16()).unwrap_or(80);
                        let is_studio = host.as_ref().is_some_and(|h| match &hosted {
                            Some(site) => h.as_str() == site.studio,
                            None => matches!(h.host(), "127.0.0.1" | "localhost"),
                        });
                        if old_port.is_none() && is_studio {
                            // The Vite development server only forwards /api.
                            let port = if cfg!(debug_assertions) && port == 5173 {
                                host_port
                            } else {
                                port
                            };
                            req.extensions_mut().insert(Proxy { port, hosted });
                            return next.run(req).await;
                        }
                        // App paths may contain private records, tokens or launch tickets.
                        crate::telemetry::request(req.method().clone(), "app", async move {
                            if host.is_none() || old_port.is_some_and(|p| p != port) {
                                return StatusCode::FORBIDDEN.into_response();
                            }
                            let studio_port = if old_port.is_some() { host_port } else { port };
                            let Some(id) = project(&req, port, studio_port, hosted.as_deref()) else {
                                return StatusCode::FORBIDDEN.into_response();
                            };
                            Span::current().record("project_id", tracing::field::display(id));
                            let access = match auth.app(id, &req) {
                                Ok(access) => access,
                                Err(response) => return response,
                            };
                            req.extensions_mut().insert(access);
                            if let Some(site) = hosted {
                                req.extensions_mut().insert(site);
                            }
                            let connection = stop.clone();
                            let serve = async {
                                let target = resolve(id).await;
                                serve_project(
                                    req,
                                    id,
                                    port,
                                    studio_port,
                                    [host_port, legacy.unwrap_or(0)],
                                    target,
                                    connection,
                                )
                                .await
                            };
                            tokio::select! {
                                biased;
                                _ = stop.cancelled() => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                                mut response = serve => {
                                    response.extensions_mut().insert(id);
                                    response
                                },
                            }
                        })
                        .await
                    }
                },
            ))
    };
    let main = serve(studio, None);
    // Keep previous bookmarks and browser-only data reachable on upgraded
    // installations. The old listener never exposes the workspace.
    let Some(port) = legacy else { return Ok(main) };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .with_context(|| {
            format!(
                "Cannot bind the saved app port {port}. Free it to keep browser storage available."
            )
        })?;
    let app = serve(Router::new(), Some(port));
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await
        {
            tracing::error!(kind = ?err.kind(), "Legacy app listener stopped");
        }
    });
    Ok(main)
}

async fn serve_project<G: RuntimeLease>(
    req: Request,
    id: MachineId,
    port: u16,
    studio_port: u16,
    listeners: [u16; 2],
    target: Result<(u16, G)>,
    stop: CancellationToken,
) -> Response {
    if let Err(err) = &target
        && let Some(crate::project_error::ProjectError::Capacity) = err.downcast_ref()
    {
        return crate::project_error::ProjectError::Capacity.into_response();
    }
    let Ok((upstream, guard)) = target else {
        tracing::warn!("Could not open the app runtime");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "The app is unavailable. Check its status in Lumi.",
        )
            .into_response();
    };
    if upstream == 0 || listeners.contains(&upstream) {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    let hosted = req
        .extensions()
        .get::<Arc<crate::hosting::Hosted>>()
        .cloned();
    match forward(req, upstream, guard, stop).await {
        Ok(mut response) => {
            protect(
                response.headers_mut(),
                id,
                port,
                studio_port,
                hosted.as_deref(),
            );
            response
        }
        Err(_) => {
            tracing::warn!("App proxy could not reach the server");
            (
                StatusCode::BAD_GATEWAY,
                "The app server is unavailable. Check its logs in Lumi.",
            )
                .into_response()
        }
    }
}

fn studio_origins(host_port: u16) -> Vec<String> {
    let mut ports = vec![host_port];
    if cfg!(debug_assertions) {
        ports.push(5173);
    }
    ports
        .into_iter()
        .flat_map(|port| {
            [
                format!("http://127.0.0.1:{port}"),
                format!("http://localhost:{port}"),
            ]
        })
        .collect()
}

// Reject ambiguous routing and third-party writes before waking a VM.
fn project(
    req: &Request,
    port: u16,
    host_port: u16,
    hosted: Option<&crate::hosting::Hosted>,
) -> Option<MachineId> {
    let h = req.headers();
    if h.contains_key("service-worker")
        || h.get("sec-fetch-dest")
            .is_some_and(|v| v == "serviceworker")
    {
        return None;
    }
    let host = h.get(header::HOST)?.to_str().ok()?;
    if let Some(site) = hosted {
        let id: MachineId = host
            .strip_suffix(&format!(".{}", site.apps))?
            .parse()
            .ok()?;
        let origin = format!("https://{host}");
        let supplied = h.get(header::ORIGIN);
        if host != format!("{id}.{}", site.apps)
            || supplied.is_some_and(|v| *v != origin)
            || (supplied.is_none() && (!req.method().is_safe() || websocket(h)))
        {
            return None;
        }
        if h.get("sec-fetch-site")
            .is_some_and(|v| v != "none" && v != "same-origin")
        {
            let doc = h.get("sec-fetch-dest").is_some_and(|v| v == "document");
            let iframe = h.get("sec-fetch-dest").is_some_and(|v| v == "iframe")
                && (req.uri().path() == "/lumi/_session"
                    || h.get(header::REFERER)
                        .and_then(|s| s.to_str().ok())
                        .is_some_and(|s| s.starts_with(&format!("https://{}/", site.studio))));
            if req.method() != Method::GET || (!doc && !iframe) {
                return None;
            }
        }
        return Some(id);
    }
    let id: MachineId = host
        .strip_suffix(&format!(".localhost:{port}"))?
        .parse()
        .ok()?;
    let origin = format!("http://{host}");
    if host != format!("{id}.localhost:{port}")
        || h.get_all(header::ORIGIN).iter().any(|v| *v != origin)
    {
        return None;
    }
    if h.get("sec-fetch-site")
        .is_some_and(|v| v != "none" && v != "same-origin")
    {
        let studio = studio_origins(host_port);
        let referer = h.get(header::REFERER)?.to_str().ok()?;
        if req.method() != Method::GET
            || !h
                .get("sec-fetch-dest")
                .is_some_and(|v| v == "iframe" || v == "document")
            || !studio
                .iter()
                .any(|base| referer.starts_with(&format!("{base}/")))
        {
            return None;
        }
    }
    Some(id)
}

fn protect(
    h: &mut HeaderMap,
    id: MachineId,
    port: u16,
    host_port: u16,
    hosted: Option<&crate::hosting::Hosted>,
) {
    let (ancestors, ws) = match hosted {
        Some(site) => (
            format!("https://{}", site.studio),
            format!("wss://{id}.{}", site.apps),
        ),
        None => (
            studio_origins(host_port).join(" "),
            format!("ws://{id}.localhost:{port}"),
        ),
    };
    let policy = format!(
        "frame-ancestors 'self' {ancestors}; default-src 'self' data: blob:; script-src 'self' 'unsafe-inline' 'unsafe-eval' blob:; style-src 'self' 'unsafe-inline'; connect-src 'self' {ws}; object-src 'none'; base-uri 'self'; form-action 'self'"
    );
    h.append(header::CONTENT_SECURITY_POLICY, policy.parse().unwrap());
    h.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    // A development server may send SAMEORIGIN. The narrower parent list above
    // explicitly allows the studio while excluding other project frames.
    h.remove(header::X_FRAME_OPTIONS);
    h.remove(header::ACCESS_CONTROL_ALLOW_ORIGIN);
    h.remove(header::ACCESS_CONTROL_ALLOW_CREDENTIALS);
    h.remove("clear-site-data");
    // Never set a domain-wide cookie on behalf of a project.
    h.retain(|name, value| {
        *name != header::SET_COOKIE || value.to_str().is_ok_and(AppAccess::allows_cookie)
    });
}

fn strip_hop_headers(h: &mut HeaderMap, websocket: bool) {
    let names: Vec<String> = h
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|s| s.trim().to_owned())
        .collect();
    for name in names {
        h.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "forwarded",
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-proto",
    ] {
        h.remove(name);
    }
    if websocket {
        h.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
        h.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    }
}

fn websocket(h: &HeaderMap) -> bool {
    h.get(header::UPGRADE)
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"))
        && h.get_all(header::CONNECTION)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|s| s.split(','))
            .any(|p| p.trim().eq_ignore_ascii_case("upgrade"))
}

#[tracing::instrument(name = "app.proxy", skip_all, fields(otel.kind = "client"))]
async fn forward<G: RuntimeLease>(
    mut req: Request,
    port: u16,
    guard: G,
    stop: CancellationToken,
) -> Result<Response> {
    let fallback = if req.method() == Method::GET {
        match req.uri().path() {
            "/lumi/carbon.js" => crate::http::WEB.get_file("runtime/carbon.js"),
            "/lumi/echarts.js" => crate::http::WEB.get_file("runtime/echarts.js"),
            _ => None,
        }
    } else {
        None
    };
    let host = req.headers()[header::HOST].clone();
    let upgrade = websocket(req.headers()) && req.method() == Method::GET;
    let browser = upgrade.then(|| hyper::upgrade::on(&mut req));
    let access = req
        .extensions_mut()
        .remove::<AppAccess>()
        .context("Missing project access")?;
    let hosted = req
        .extensions()
        .get::<Arc<crate::hosting::Hosted>>()
        .is_some();
    let headers = req.headers_mut();
    // Traefik appends the socket peer. Omit ambiguous addresses rather
    // than passing an arbitrary client-supplied chain to an application.
    let peer = if hosted && headers.get_all("x-forwarded-for").iter().count() == 1 {
        headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<std::net::IpAddr>().ok())
    } else {
        None
    };
    strip_hop_headers(headers, upgrade);
    headers.retain(|name, _| {
        let name = name.as_str().replace('_', "-");
        !name.starts_with("x-forwarded-") && name != "x-real-ip"
    });
    if hosted {
        headers.insert("x-forwarded-host", host.clone());
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        if let Some(peer) = peer {
            headers.insert("x-forwarded-for", peer.to_string().parse()?);
        }
    }
    headers.insert(header::HOST, host);
    headers.remove(header::AUTHORIZATION);
    access.apply(headers);
    // Apps can correlate their own traces without trusting the browser's IDs.
    headers.remove("traceparent");
    headers.remove("tracestate");
    TraceContextPropagator::new()
        .inject_context(&Span::current().context(), &mut HeaderInjector(headers));
    let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .inspect_err(|_| guard.mark_unhealthy())?;
    let (mut sender, conn) = http1::handshake(TokioIo::new(tcp))
        .await
        .inspect_err(|_| guard.mark_unhealthy())?;
    let guard = Arc::new(guard);
    let active = guard.clone();
    let (switched, pending) = oneshot::channel::<(OnUpgrade, OnUpgrade)>();
    tokio::spawn(
        async move {
            // The activity guard must survive slow response bodies, SSE and HMR.
            let stream = async {
                if conn.with_upgrades().await.is_ok()
                    && let Ok((browser, guest)) = pending.await
                    && let Ok((a, b)) = tokio::try_join!(browser, guest)
                {
                    let started = std::time::Instant::now();
                    tracing::debug!("App WebSocket opened");
                    let result =
                        copy_bidirectional(&mut TokioIo::new(a), &mut TokioIo::new(b)).await;
                    let duration_ms = started.elapsed().as_millis() as u64;
                    if result.is_err() {
                        tracing::warn!(duration_ms, "App WebSocket interrupted");
                    } else {
                        tracing::debug!(duration_ms, "App WebSocket closed");
                    }
                }
            };
            tokio::select! {
                _ = stream => (),
                _ = access.closed() => (),
                _ = stop.cancelled() => (),
            }
            drop(active);
        }
        .in_current_span(),
    );
    // The server might have performed a write before its connection failed.
    // Let the next request revalidate the VM without replaying this one.
    let mut resp = sender.send_request(req).await.inspect_err(|error| {
        if !error.is_user() {
            guard.mark_unhealthy();
        }
    })?;
    let upgraded = resp.status() == StatusCode::SWITCHING_PROTOCOLS;
    if upgraded {
        ensure!(websocket(resp.headers()), "Unsupported upgrade");
        let browser = browser.context("Unsolicited upgrade")?;
        let _ = switched.send((browser, hyper::upgrade::on(&mut resp)));
    }
    if resp.status() == StatusCode::NOT_FOUND
        && let Some(file) = fallback
    {
        return Ok((
            [(header::CONTENT_TYPE, "text/javascript")],
            Body::from(file.contents()),
        )
            .into_response());
    }
    strip_hop_headers(resp.headers_mut(), upgraded);
    Ok(resp.map(Body::new))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    impl RuntimeLease for () {
        fn mark_unhealthy(&self) {}
    }

    impl RuntimeLease for Arc<()> {
        fn mark_unhealthy(&self) {}
    }

    impl RuntimeLease for Arc<AtomicUsize> {
        fn mark_unhealthy(&self) {
            self.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn hosted_writes_and_upgrades_require_the_machine_origin() -> Result<()> {
        let config = crate::hosting::Config::parse(
            Some(7842),
            None,
            Some("https://studio.test".into()),
            Some("apps.test".into()),
            Some("127.0.0.1".into()),
        )?;
        let site = config.hosted.unwrap();
        let id = MachineId::ephemeral();
        let host = format!("{id}.apps.test");
        let origin = format!("https://{host}");
        let resolve = |req: &Request| project(req, 80, 80, Some(&site));
        for method in [Method::PUT, Method::GET] {
            let mut request = axum::http::Request::builder()
                .method(method.clone())
                .header(header::HOST, &host)
                .body(Body::empty())?;
            if method == Method::GET {
                request
                    .headers_mut()
                    .insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
                request
                    .headers_mut()
                    .insert(header::UPGRADE, HeaderValue::from_static("websocket"));
            }
            assert_eq!(resolve(&request), None);
            for value in ["https://studio.test", "https://sibling.apps.test", "null"] {
                request.headers_mut().insert(header::ORIGIN, value.parse()?);
                assert_eq!(resolve(&request), None);
            }
            request
                .headers_mut()
                .insert(header::ORIGIN, origin.parse()?);
            assert_eq!(resolve(&request), Some(id));
            request
                .headers_mut()
                .insert(header::HOST, format!("another.{host}").parse()?);
            assert_eq!(resolve(&request), None);
        }
        let mut headers = HeaderMap::new();
        protect(&mut headers, id, 80, 80, Some(&site));
        let csp = headers[header::CONTENT_SECURITY_POLICY].to_str()?;
        assert!(csp.contains(&format!("wss://{host}")));
        assert!(csp.contains("https://studio.test"));
        assert!(!csp.contains("localhost"));
        Ok(())
    }

    #[test]
    fn validate_project_origin_before_waking() {
        let id = MachineId::ephemeral();
        let port = 23380;
        let expected = format!("{id}.localhost:{port}");
        let ok = |host: &str| Request::builder().uri("/").header("host", host);
        let route = |builder: axum::http::request::Builder| {
            let request = builder.body(Body::empty()).unwrap();
            crate::http::authority(&request)?;
            project(&request, port, 7842, None)
        };
        assert_eq!(route(ok(&expected)), Some(id));
        assert_eq!(
            route(
                ok(&expected)
                    .header("sec-fetch-site", "cross-site")
                    .header("referer", "http://127.0.0.1:7842/")
                    .header("sec-fetch-dest", "iframe")
            ),
            Some(id)
        );
        assert_eq!(
            route(
                ok(&expected)
                    .header("sec-fetch-site", "cross-site")
                    .header("referer", "http://127.0.0.1:78420/")
                    .header("sec-fetch-dest", "iframe")
            ),
            None
        );
        assert_eq!(route(ok("localhost:7842")), None);
        assert_eq!(route(ok(&format!("{id}.localhost:7842"))), None);
        assert_eq!(
            route(ok(&expected).uri("http://127.0.0.1:7842/api/projects")),
            None
        );
        assert_eq!(
            route(ok(&expected).header("service-worker", "script")),
            None
        );
        assert_eq!(route(ok(&expected).header("origin", "null")), None);
        assert_eq!(
            route(ok(&expected).header(
                "origin",
                format!("http://{}.localhost:{port}", MachineId::ephemeral())
            )),
            None
        );
        assert_eq!(
            route(
                ok(&expected)
                    .method("POST")
                    .header("origin", format!("http://{expected}"))
            ),
            Some(id)
        );
    }

    #[tokio::test]
    async fn a_forwarded_studio_and_old_bookmarks_keep_separate_routes() -> Result<()> {
        use tower::ServiceExt;
        let dir = tempfile::tempdir()?;
        let studio_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = studio_listener.local_addr()?.port();
        let legacy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let old_port = legacy.local_addr()?.port();
        fs::write(dir.path().join("preview-port"), old_port.to_string())?;
        drop((legacy, studio_listener));
        let (_listener, saved) = bind(dir.path(), port).await?;
        assert_eq!(saved, Some(old_port));
        let studio = Router::new().route(
            "/api/status",
            axum::routing::get(
                |axum::Extension(Proxy { port, .. }): axum::Extension<Proxy>| async move {
                    port.to_string()
                },
            ),
        );
        let id = MachineId::ephemeral();
        let stop = CancellationToken::new();
        let _shutdown = stop.clone().drop_guard();
        let app = routes(
            studio,
            port,
            saved,
            Auth::default(),
            stop,
            move |key| async move {
                assert_eq!(key, id);
                Err::<(u16, ()), _>(anyhow::anyhow!("VM unavailable"))
            },
        )
        .await?;
        let request = |host: &str| Request::builder().uri("/api/status").header("Host", host);
        let status = app
            .clone()
            .oneshot(request("localhost:9123").body(Body::empty())?)
            .await?;
        assert_eq!(axum::body::to_bytes(status.into_body(), 32).await?, "9123");
        for (host, expected) in [
            (
                format!("{id}.localhost:9123"),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            ("unrelated.example:9123".into(), StatusCode::FORBIDDEN),
            ("localhost:99999".into(), StatusCode::FORBIDDEN),
        ] {
            let response = app
                .clone()
                .oneshot(request(&host).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), expected);
        }
        for (host, expected) in [
            (format!("{id}.localhost:{old_port}"), "503"),
            (format!("localhost:{old_port}"), "403"),
            (format!("{id}.localhost:{port}"), "403"),
        ] {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, old_port)).await?;
            stream
                .write_all(
                    format!(
                        "GET /api/status HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await?;
            let mut result = String::new();
            stream.read_to_string(&mut result).await?;
            assert!(result.starts_with(&format!("HTTP/1.1 {expected}")));
        }
        Ok(())
    }

    #[tokio::test]
    async fn failures_mark_the_runtime_unhealthy_without_replaying_a_write() -> Result<()> {
        use tower::ServiceExt;
        // Reserve a port without listening so the first connection is refused.
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.bind((Ipv4Addr::LOCALHOST, 0).into())?;
        let upstream = socket.local_addr()?.port();
        let marks = Arc::new(AtomicUsize::new(0));
        let lease = marks.clone();
        let stop = CancellationToken::new();
        let _shutdown = stop.clone().drop_guard();
        let app = routes(
            Router::new(),
            7842,
            None,
            Auth::default(),
            stop,
            move |_| {
                let lease = lease.clone();
                async move { Ok((upstream, lease)) }
            },
        )
        .await?;
        let host = format!("{}.localhost:7842", MachineId::ephemeral());
        let first = Request::get("/")
            .header(header::HOST, &host)
            .body(Body::empty())?;
        let refused = app.clone().oneshot(first).await?;
        assert_eq!(refused.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(marks.load(Ordering::SeqCst), 1);

        let backend = socket.listen(1)?;
        let server = async {
            let (socket, _) = backend.accept().await?;
            let mut input = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                ensure!(input.read_line(&mut headers).await? > 0, "missing headers");
            }
            let mut data = [0; 4];
            input.read_exact(&mut data).await?;
            assert_eq!(&data, b"save");
            // Close after reading the write but before sending any reply.
            drop(input);
            Ok::<_, anyhow::Error>(())
        };
        let request = Request::post("/save")
            .header(header::HOST, host)
            .body(Body::from("save"))?;
        let (received, response) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(server, app.oneshot(request))
        })
        .await?;
        received?;
        assert_eq!(response?.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(marks.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_drains_an_open_event_stream_without_waiting_for_the_client() -> Result<()> {
        let backend = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let upstream = backend.local_addr()?.port();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let stop = CancellationToken::new();
        let shutdown = stop.clone().drop_guard();
        let app = routes(
            Router::new(),
            port,
            None,
            Auth::default(),
            stop.clone(),
            move |_| async move { Ok((upstream, ())) },
        )
        .await?;
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(stop.cancelled_owned())
                .await
        });
        let trial = async {
            let mut browser = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
            let host = format!("{}.localhost:{port}", MachineId::ephemeral());
            browser
                .write_all(format!("GET /events HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
                .await?;
            let (socket, _) = backend.accept().await?;
            let mut guest = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                ensure!(guest.read_line(&mut headers).await? > 0, "missing headers");
            }
            guest.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: ready\n\n").await?;
            let mut browser = BufReader::new(browser);
            let mut data = String::new();
            while !data.contains("data: ready") {
                ensure!(browser.read_line(&mut data).await? > 0, "missing event");
            }
            drop(shutdown);
            server.await??;
            assert_eq!(guest.read(&mut [0; 1]).await?, 0);
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(5), trial).await??;
        Ok(())
    }

    // Accept the POST followed by the WebSocket upgrade from the same proxy.
    async fn serve_test_backend(backend: TcpListener) -> Result<()> {
        let (mut conn, _) = backend.accept().await?;
        let mut data = [0; 1024];
        let mut n = 0;
        while !data[..n].ends_with(b"test") {
            let len = conn.read(&mut data[n..]).await?;
            ensure!(len > 0, "request incomplete");
            n += len;
        }
        let received = std::str::from_utf8(&data[..n])?;
        assert!(received.starts_with("POST /add?x=1 HTTP/1.1"));
        assert!(!received.contains("private"));
        let context = received
            .lines()
            .find_map(|line| line.strip_prefix("traceparent: "))
            .unwrap();
        let id = context.split('-').nth(1).unwrap();
        assert_eq!(id.len(), 32);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\
             Access-Control-Allow-Origin: *\r\nX-Seen: {id}\r\nX-Trace-Id: forged\r\n\
             Set-Cookie: a=1\r\nSet-Cookie: forged=1; Domain=localhost\r\n\
             Set-Cookie: b=2\r\n\r\ndone"
        );
        conn.write_all(response.as_bytes()).await?;
        drop(conn);
        let (ws, _) = backend.accept().await?;
        let mut stream = BufReader::new(ws);
        loop {
            let mut line = String::new();
            ensure!(
                stream.read_line(&mut line).await? > 0,
                "websocket handshake missing"
            );
            if line == "\r\n" {
                break;
            }
        }
        stream.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n").await?;
        let mut bytes = [0; 4];
        stream.read_exact(&mut bytes).await?;
        assert_eq!(&bytes, b"ping");
        stream.write_all(b"pong").await?;
        assert_eq!(stream.read(&mut bytes).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn forward_requests_stream_responses_and_upgrade_websockets() -> Result<()> {
        use opentelemetry::trace::TracerProvider;
        use tracing_subscriber::prelude::*;
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder().build();
        // Parallel router tests can register http.request on another thread.
        // Use a process-wide subscriber as the server does, so the first
        // request can't cache that span as disabled for the proxy test.
        tracing::subscriber::set_global_default(
            tracing_subscriber::registry()
                .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("proxy-test"))),
        )?;
        let dir = tempfile::tempdir()?;
        let backend = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let upstream = backend.local_addr()?.port();
        let id = MachineId::ephemeral();
        let live = Arc::new(());
        let observe = Arc::downgrade(&live);
        let (listener, legacy) = bind(dir.path(), 0).await?;
        let port = listener.local_addr()?.port();
        assert!(legacy.is_none());
        let stop = CancellationToken::new();
        let shutdown = stop.clone().drop_guard();
        let app = routes(
            Router::new(),
            port,
            legacy,
            Auth::default(),
            stop,
            move |key| {
                let leased = live.clone();
                async move {
                    ensure!(key == id, "unknown project");
                    Ok((upstream, leased))
                }
            },
        )
        .await?;
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let proxy = Proxy { port, hosted: None };
        let host = format!("{id}.localhost:{port}");
        assert_eq!(proxy.url(id), format!("http://{host}/"));
        assert_eq!(proxy.frame_src(), format!("http://*.localhost:{port}"));
        assert_eq!(
            fs::read_to_string(dir.path().join("preview-port"))?.trim(),
            port.to_string()
        );
        let server = tokio::spawn(serve_test_backend(backend));
        let address = (Ipv4Addr::LOCALHOST, port);
        let trial = async {
            let mut client = TcpStream::connect(address).await?;
            let request = format!(
                "POST /add?x=1 HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\
                 Authorization: private\r\nX_Forwarded_Extra: private\r\nX-Real_Ip: private\r\n\
                 Traceparent: private\r\nTracestate: private\r\nContent-Length: 4\r\n\r\ntest"
            );
            client.write_all(request.as_bytes()).await?;
            let mut result = String::new();
            client.read_to_string(&mut result).await?;
            assert!(result.starts_with("HTTP/1.1 200"));
            let id = result
                .lines()
                .find_map(|line| line.strip_prefix("x-seen: "))
                .unwrap();
            assert!(result.contains(&format!("x-trace-id: {id}\r\n")));
            assert!(!result.contains("forged"));
            let cookies = result
                .lines()
                .filter_map(|line| line.strip_prefix("set-cookie: "));
            assert!(cookies.eq(["a=1", "b=2"]));
            assert!(result.ends_with("done"));
            assert!(result.contains(&format!("frame-ancestors 'self' http://127.0.0.1:{port}")));
            assert!(
                !result
                    .to_lowercase()
                    .contains("access-control-allow-origin:")
            );
            let mut ws = BufReader::new(TcpStream::connect(address).await?);
            ws.write_all(format!("GET /ws HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n").as_bytes()).await?;
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                ensure!(ws.read_line(&mut head).await? > 0, "upgrade failed");
            }
            assert!(head.starts_with("HTTP/1.1 101"));
            assert_eq!(observe.strong_count(), 2, "VM lease must span upgrades");
            ws.write_all(b"ping").await?;
            let mut pong = [0; 4];
            ws.read_exact(&mut pong).await?;
            assert_eq!(&pong, b"pong");
            drop(shutdown);
            server.await??;
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(5), trial).await??;
        Ok(())
    }
}
