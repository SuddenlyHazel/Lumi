//! Private, aggregate operational data. No project, identity or request path
//! is a metric label. Scrapes only sample the registry and filesystem.
use crate::{machines::Pool, prelude::*};
use axum::{
    Router,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use prometheus::{
    Encoder, HistogramVec, IntCounter, IntGauge, TextEncoder, register_histogram_vec,
    register_int_counter, register_int_gauge,
};
use std::{
    net::SocketAddr,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

struct Metrics {
    wake: HistogramVec,
    http: HistogramVec,
    suspended: IntCounter,
    refused: IntCounter,
    written: IntCounter,
    reused: IntCounter,
    limit: IntGauge,
    running: IntGauge,
    reserved: IntGauge,
    busy: IntGauge,
    active: IntGauge,
    drops: IntGauge,
    disk: IntGauge,
}

static METRICS: LazyLock<Metrics> = LazyLock::new(|| Metrics {
    wake: register_histogram_vec!(
        "lumi_wake_seconds",
        "Time to open a machine.",
        &["outcome"],
        vec![0.25, 1., 2., 5., 10., 20., 30., 48., 60., 120.]
    )
    .unwrap(),
    http: register_histogram_vec!(
        "lumi_http_seconds",
        "HTTP request duration including streams.",
        &["status_class"]
    )
    .unwrap(),
    suspended: register_int_counter!("lumi_suspensions_total", "Completed suspensions.").unwrap(),
    refused: register_int_counter!(
        "lumi_capacity_refusals_total",
        "Starts refused at capacity."
    )
    .unwrap(),
    written: register_int_counter!("lumi_checkpoint_bytes_total", "New checkpoint bytes.").unwrap(),
    reused: register_int_counter!(
        "lumi_checkpoint_reused_bytes_total",
        "Reused checkpoint bytes."
    )
    .unwrap(),
    limit: register_int_gauge!(
        "lumi_machine_limit",
        "Configured concurrent VM limit, zero when unset."
    )
    .unwrap(),
    running: register_int_gauge!(
        "lumi_machines_running",
        "Machines with a registered runtime."
    )
    .unwrap(),
    reserved: register_int_gauge!(
        "lumi_machines_reserved",
        "Occupied slots including running machines and transitions."
    )
    .unwrap(),
    busy: register_int_gauge!("lumi_machines_busy", "VMs with active leases.").unwrap(),
    active: register_int_gauge!(
        "lumi_service_connections",
        "Open service streams and UDP conversations."
    )
    .unwrap(),
    drops: register_int_gauge!(
        "lumi_udp_drops",
        "Dropped UDP ingress packets for registered machines."
    )
    .unwrap(),
    disk: register_int_gauge!(
        "lumi_workspace_available_bytes",
        "Space available to Lumi on the workspace filesystem."
    )
    .unwrap(),
});

pub fn wake(elapsed: Duration, ok: bool) {
    METRICS
        .wake
        .with_label_values(&[if ok { "success" } else { "error" }])
        .observe(elapsed.as_secs_f64());
}
pub fn request(status: Option<StatusCode>, elapsed: Duration) {
    let class = match status.map(|s| s.as_u16() / 100) {
        Some(1) => "1xx",
        Some(2) => "2xx",
        Some(3) => "3xx",
        Some(4) => "4xx",
        Some(5) => "5xx",
        _ => "cancelled",
    };
    METRICS
        .http
        .with_label_values(&[class])
        .observe(elapsed.as_secs_f64());
}
pub fn suspended() {
    METRICS.suspended.inc()
}
pub fn refused() {
    METRICS.refused.inc()
}
pub fn checkpoint(receipt: &Value) {
    METRICS
        .written
        .inc_by(receipt["sizeBytes"].as_u64().unwrap_or(0));
    METRICS
        .reused
        .inc_by(receipt["reusedBytes"].as_u64().unwrap_or(0));
}

async fn scrape(pool: Pool, site: Workspace) -> Result<Response> {
    let m = &*METRICS;
    // Establish a zero baseline so increase() counts the first failed wake.
    for outcome in ["success", "error"] {
        m.wake.with_label_values(&[outcome]);
    }
    let sample = pool.sample().await;
    m.limit.set(sample.limit as i64);
    m.running.set(sample.running as i64);
    m.reserved.set(sample.reserved as i64);
    m.busy.set(sample.busy as i64);
    m.active.set(sample.active as i64);
    m.drops.set(sample.drops as i64);
    let stats = rustix::fs::statvfs(site.root())?;
    m.disk
        .set(stats.f_bavail.saturating_mul(stats.f_frsize) as i64);
    let mut data = Vec::new();
    let encoder = TextEncoder::new();
    encoder.encode(&prometheus::gather(), &mut data)?;
    Ok(([(header::CONTENT_TYPE, encoder.format_type())], data).into_response())
}

pub struct Listener {
    listener: TcpListener,
    token: String,
    pub port: u16,
}

pub async fn bind() -> Result<Option<Listener>> {
    let Some(address) = std::env::var_os("LUMI_ADMIN_BIND") else {
        return Ok(None);
    };
    let addr: SocketAddr = address
        .to_string_lossy()
        .parse()
        .context("Invalid LUMI_ADMIN_BIND address.")?;
    ensure!(
        addr.port() != 0
            && match addr.ip() {
                std::net::IpAddr::V4(ip) =>
                    ip.is_loopback()
                        || ip.is_private()
                        || ip.is_link_local()
                        || ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]),
                std::net::IpAddr::V6(ip) =>
                    ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
            },
        "Choose a specific private LUMI_ADMIN_BIND and port."
    );
    let file = std::env::var_os("LUMI_METRICS_TOKEN_FILE")
        .context("Set LUMI_METRICS_TOKEN_FILE for monitoring.")?;
    let secret = std::fs::read_to_string(file).context("Cannot read LUMI_METRICS_TOKEN_FILE.")?;
    ensure!(!secret.trim().is_empty(), "Empty LUMI_METRICS_TOKEN_FILE.");
    let token = format!("Bearer {}", secret.trim());
    let listener = TcpListener::bind(addr)
        .await
        .context("Cannot bind LUMI_ADMIN_BIND.")?;
    Ok(Some(Listener {
        listener,
        token,
        port: addr.port(),
    }))
}

pub fn start(
    bound: Option<Listener>,
    site: &Workspace,
    pool: Pool,
    shutdown: CancellationToken,
) -> Arc<AtomicBool> {
    let ready = Arc::new(AtomicBool::new(false));
    let Some(Listener {
        listener, token, ..
    }) = bound
    else {
        return ready;
    };
    let check = ready.clone();
    let site = site.clone();
    let router = Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route(
            "/readyz",
            get(move || async move {
                if check.load(Ordering::Acquire) && crate::vm::status() == "KVM accessible" {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }),
        )
        .route(
            "/metrics",
            get(move |headers: HeaderMap| async move {
                if !headers
                    .get(header::AUTHORIZATION)
                    .is_some_and(|v| *v == token)
                {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                scrape(pool, site)
                    .await
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }),
        );
    let closing = ready.clone();
    tokio::spawn(async move {
        let stop = async move {
            shutdown.cancelled().await;
            closing.store(false, Ordering::Release);
        };
        if axum::serve(listener, router)
            .with_graceful_shutdown(stop)
            .await
            .is_err()
        {
            tracing::error!("Monitoring listener failed");
        }
    });
    ready
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn monitoring_checks_authorization_and_never_starts_a_guest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let pool = Pool::new(site.clone(), Default::default()).with_limit(Some(2))?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let bound = Listener {
            listener,
            token: "Bearer fixture-only".into(),
            port: address.port(),
        };
        let draining = CancellationToken::new();
        let _shutdown = draining.clone().drop_guard();
        let _ready = start(Some(bound), &site, pool.clone(), draining);
        let client = reqwest::Client::builder().no_proxy().build()?;
        let get = |path: &str| client.get(format!("http://{address}/{path}"));
        assert_eq!(get("healthz").send().await?.status(), 200);
        assert_eq!(get("readyz").send().await?.status(), 503);
        assert_eq!(get("metrics").send().await?.status(), 401);
        assert_eq!(
            get("metrics").bearer_auth("wrong").send().await?.status(),
            401
        );
        wake(Duration::from_millis(100), false);
        refused();
        suspended();
        let metrics = get("metrics")
            .bearer_auth("fixture-only")
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        for sample in [
            "lumi_machine_limit 2",
            "lumi_machines_running 0",
            "lumi_machines_reserved 0",
            "lumi_wake_seconds_count{outcome=\"error\"} ",
            "lumi_suspensions_total ",
            "lumi_capacity_refusals_total ",
            "lumi_workspace_available_bytes ",
        ] {
            assert!(metrics.contains(sample), "Missing {sample}");
        }
        assert!(!metrics.contains("fixture-only"));
        assert_eq!(pool.sample().await.reserved, 0);
        Ok(())
    }
}
