use crate::prelude::*;
use crate::{
    auth::{self, Auth, User},
    repository::{Query, Reader, Reply},
    store::{Brief, Project},
};
use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderValue, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use include_dir::{Dir, include_dir};
#[cfg(not(feature = "microvm"))]
use std::net::Ipv4Addr;
use tower_http::set_header::SetResponseHeaderLayer;
use tracing::Span;

pub(crate) static WEB: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/web/dist");
type ApiError = (StatusCode, String);
type ApiResult<T> = Result<Json<T>, ApiError>;

#[tracing::instrument(name = "workspace.database", skip_all)]
async fn database<T: Send + 'static>(
    task: impl FnOnce() -> Result<T> + Send + 'static,
) -> ApiResult<T> {
    let span = Span::current();
    tokio::task::spawn_blocking(move || span.in_scope(task))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r)
        .map(Json)
        .map_err(|_| {
            tracing::error!("Workspace operation failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not access the workspace.".into(),
            )
        })
}

async fn list(
    State(site): State<Workspace>,
    Extension(user): Extension<User>,
) -> ApiResult<Vec<Project>> {
    database(move || site.list_for(Some(&user.id))).await
}

async fn create(
    State(site): State<Workspace>,
    Extension(user): Extension<User>,
    Json(mut input): Json<Brief>,
) -> ApiResult<Project> {
    input
        .validate()
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let created = database(move || site.create_for(input, &user.id)).await?;
    Span::current().record("project_id", tracing::field::display(created.id));
    Ok(created)
}

async fn update(
    State(site): State<Workspace>,
    Extension(user): Extension<User>,
    Json(mut input): Json<Project>,
) -> ApiResult<Project> {
    Span::current().record("project_id", tracing::field::display(input.id));
    auth::check_owner(site.clone(), user, input.id)
        .await
        .map_err(|code| (code, "Project unavailable.".into()))?;
    input
        .brief
        .validate()
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    database(move || site.update(input))
        .await?
        .0
        .map(Json)
        .ok_or_else(|| {
            (
                StatusCode::CONFLICT,
                "This draft changed elsewhere. Reopen it to see the latest version.".into(),
            )
        })
}

async fn app(State(site): State<Workspace>, Path(id): Path<MachineId>) -> ApiResult<Value> {
    database(move || Ok(site.app(id)?.summary())).await
}

async fn versions(
    State(site): State<Workspace>,
    Path(id): Path<MachineId>,
) -> ApiResult<Vec<crate::store::Version>> {
    database(move || site.versions(id)).await
}

fn source_unavailable() -> ApiError {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Lumi couldn't read the saved code. Check the project's VM disk and Git repository.".into(),
    )
}

async fn diff(
    State(site): State<Workspace>,
    Extension(reader): Extension<Reader>,
    Path((id, n)): Path<(MachineId, i64)>,
) -> ApiResult<Value> {
    let query = database(move || {
        let Some(commit) = site.version_commit(id, n)? else {
            return Ok(None);
        };
        let before = if n > 1 {
            Some(
                site.version_commit(id, n - 1)?
                    .ok_or_else(|| anyhow::anyhow!("Missing prior version"))?,
            )
        } else {
            None
        };
        Ok(Some(Query::Diff { before, commit }))
    })
    .await?
    .0
    .ok_or_else(|| (StatusCode::NOT_FOUND, "Version unavailable.".into()))?;
    match reader.read_source(id, query).await {
        Ok(Reply::Diff { files, diff }) => {
            Ok(Json(json!({"version":n, "files":files, "diff":diff})))
        }
        _ => Err(source_unavailable()),
    }
}

#[cfg(feature = "microvm")]
mod projects {
    use super::*;
    use crate::{
        machines::Pool, project_error::ProjectError, proxy::Proxy, store::publications::Publication,
    };
    use tracing::Instrument;

    type ProjectResult<T = Value> = Result<Json<T>, ProjectError>;

    #[derive(Deserialize)]
    pub struct Command {
        action: String,
    }
    #[derive(Deserialize)]
    pub struct Revision {
        revision: i64,
    }

    // Finish copying or restoring under the project lease even if the
    // initiating browser closes before the VM operation has completed.
    async fn change(
        operation: impl Future<Output = Result<Value>> + Send + 'static,
    ) -> ProjectResult {
        let value = tokio::spawn(operation.in_current_span())
            .await
            .map_err(anyhow::Error::from)??;
        Ok(Json(value))
    }

    pub async fn fork(
        Extension(pool): Extension<Pool>,
        Extension(user): Extension<User>,
        Path(id): Path<MachineId>,
        Json(input): Json<Revision>,
    ) -> ProjectResult {
        change(async move { pool.fork(id, input.revision, user.id).await }).await
    }

    fn signed_in(auth: &Auth) -> Result<(), ProjectError> {
        auth.origin()
            .map(|_| ())
            .ok_or(ProjectError::SignInRequired)
    }

    pub async fn network(
        Extension(pool): Extension<Pool>,
        Extension(user): Extension<User>,
    ) -> ProjectResult {
        Ok(Json(pool.inspect_network(user.id).await?))
    }

    pub async fn set_port_policy(
        Extension(pool): Extension<Pool>,
        Extension(auth): Extension<Auth>,
        Extension(user): Extension<User>,
        Json(input): Json<crate::machines::PortPolicy>,
    ) -> ProjectResult {
        signed_in(&auth)?;
        change(async move { pool.set_port_policy(&user.id, input).await }).await
    }

    pub async fn review_port(
        Extension(pool): Extension<Pool>,
        Extension(auth): Extension<Auth>,
        Extension(user): Extension<User>,
        Path(id): Path<i64>,
        Json(input): Json<crate::machines::Decision>,
    ) -> ProjectResult {
        signed_in(&auth)?;
        change(async move { pool.review_port(&user.id, id, input).await }).await
    }

    pub async fn catalog(
        State(site): State<Workspace>,
        Extension(auth): Extension<Auth>,
        Extension(user): Extension<User>,
    ) -> ProjectResult<Vec<Value>> {
        signed_in(&auth)?;
        database(move || site.catalog(&user.id))
            .await
            .map_err(|_| ProjectError::Internal)
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ForwardPreview {
        rollback_id: Option<String>,
    }

    pub async fn forwards(
        Extension(pool): Extension<Pool>,
        Extension(auth): Extension<Auth>,
        Path(id): Path<MachineId>,
        axum::extract::Query(target): axum::extract::Query<ForwardPreview>,
    ) -> ProjectResult {
        signed_in(&auth)?;
        Ok(Json(pool.preview_forwards(id, target.rollback_id).await?))
    }

    pub async fn publication(
        State(site): State<Workspace>,
        Extension(auth): Extension<Auth>,
        Path(id): Path<MachineId>,
    ) -> ProjectResult<Option<Value>> {
        signed_in(&auth)?;
        database(move || Ok(site.publication(id)?.as_ref().map(Publication::studio)))
            .await
            .map_err(|_| ProjectError::Internal)
    }

    pub async fn publish(
        Extension(pool): Extension<Pool>,
        Extension(auth): Extension<Auth>,
        Extension(user): Extension<User>,
        Path(id): Path<MachineId>,
        Json(input): Json<Revision>,
    ) -> ProjectResult {
        signed_in(&auth)?;
        change(async move {
            let (_, task) = pool
                .start_deployment(id, input.revision, user.id, None, None)
                .await?;
            task.await?
        })
        .await
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct Deploy {
        revision: i64,
        release: Option<String>,
        rollback_id: Option<String>,
    }

    pub async fn deploy(
        Extension(pool): Extension<Pool>,
        Extension(auth): Extension<Auth>,
        Extension(user): Extension<User>,
        Path(id): Path<MachineId>,
        Json(input): Json<Deploy>,
    ) -> Result<(StatusCode, Json<Value>), ProjectError> {
        signed_in(&auth)?;
        let accepted = change(async move {
            let (attempt, _) = pool
                .start_deployment(
                    id,
                    input.revision,
                    user.id,
                    input.rollback_id,
                    Some(input.release.unwrap_or_else(|| "unpublished".into())),
                )
                .await?;
            Ok(json!({"id":attempt}))
        })
        .await?;
        Ok((StatusCode::ACCEPTED, accepted))
    }

    pub async fn deployments(
        State(site): State<Workspace>,
        Extension(auth): Extension<Auth>,
        Path(id): Path<MachineId>,
    ) -> ProjectResult<Vec<Value>> {
        signed_in(&auth)?;
        database(move || site.deployments(id))
            .await
            .map_err(|_| ProjectError::Internal)
    }

    pub async fn deployment(
        State(site): State<Workspace>,
        Extension(auth): Extension<Auth>,
        Path((id, attempt)): Path<(MachineId, String)>,
    ) -> ProjectResult {
        signed_in(&auth)?;
        let Json(item) = database(move || site.deployment(id, &attempt, true))
            .await
            .map_err(|_| ProjectError::Internal)?;
        item.map(Json)
            .ok_or(ProjectError::NotFound("Deployment unavailable."))
    }

    pub async fn releases(
        State(site): State<Workspace>,
        Extension(auth): Extension<Auth>,
        Path(id): Path<MachineId>,
    ) -> ProjectResult<Vec<Value>> {
        signed_in(&auth)?;
        database(move || site.releases(id))
            .await
            .map_err(|_| ProjectError::Internal)
    }

    #[derive(Deserialize)]
    pub struct Unpublish {
        revision: i64,
        release: Option<String>,
    }

    pub async fn unpublish(
        Extension(pool): Extension<Pool>,
        Extension(auth): Extension<Auth>,
        Extension(user): Extension<User>,
        Path(id): Path<MachineId>,
        Json(input): Json<Unpublish>,
    ) -> ProjectResult {
        signed_in(&auth)?;
        change(async move {
            pool.unpublish(id, input.revision, user.id, auth, input.release)
                .await
        })
        .await
    }

    pub async fn undo(
        Extension(pool): Extension<Pool>,
        Path(id): Path<MachineId>,
        Json(input): Json<Revision>,
    ) -> ProjectResult {
        change(async move { pool.restore(id, None, input.revision).await }).await
    }

    pub async fn restore(
        Extension(pool): Extension<Pool>,
        Path((id, number)): Path<(MachineId, i64)>,
        Json(input): Json<Revision>,
    ) -> ProjectResult {
        change(async move { pool.restore(id, Some(number), input.revision).await }).await
    }

    #[derive(Deserialize)]
    pub struct Target {
        #[serde(default)]
        published: bool,
    }

    pub async fn services(
        Extension(pool): Extension<Pool>,
        Extension(auth): Extension<Auth>,
        Path(id): Path<MachineId>,
        axum::extract::Query(target): axum::extract::Query<Target>,
    ) -> ProjectResult {
        if target.published {
            signed_in(&auth)?;
        }
        Ok(Json(pool.services(id, target.published, None).await?))
    }

    pub async fn service_action(
        Extension(pool): Extension<Pool>,
        Extension(auth): Extension<Auth>,
        Path(id): Path<MachineId>,
        axum::extract::Query(target): axum::extract::Query<Target>,
        Json(input): Json<crate::machines::ServiceAction>,
    ) -> ProjectResult {
        if target.published {
            signed_in(&auth)?;
        }
        change(async move { pool.services(id, target.published, Some(input)).await }).await
    }

    pub async fn runtime(
        Extension(pool): Extension<Pool>,
        Extension(proxy): Extension<Proxy>,
        Path(id): Path<MachineId>,
    ) -> ProjectResult {
        Ok(Json(pool.control(id, "status", proxy.url(id)).await?))
    }

    pub async fn command(
        Extension(pool): Extension<Pool>,
        Extension(proxy): Extension<Proxy>,
        Path(id): Path<MachineId>,
        Json(Command { action }): Json<Command>,
    ) -> ProjectResult {
        change(async move { pool.control(id, &action, proxy.url(id)).await }).await
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use axum::{body::to_bytes, http::Method};

        #[tokio::test]
        async fn project_changes_separate_conflicts_from_private_failures() -> Result<()> {
            let conflict =
                ProjectError::Conflict("Reopen this project to see the latest revision.");
            let io = std::io::Error::other("private project path");
            for (error, expected, status) in [
                (anyhow::Error::new(conflict), conflict, StatusCode::CONFLICT),
                (
                    io.into(),
                    ProjectError::Internal,
                    StatusCode::INTERNAL_SERVER_ERROR,
                ),
            ] {
                let response = crate::telemetry::request(Method::POST, "/test", async move {
                    change(async move { Err(error.context("private context")) })
                        .await
                        .into_response()
                })
                .await;
                assert_eq!(response.status(), status);
                assert_eq!(response.headers()["x-trace-id"].len(), 32);
                let body = to_bytes(response.into_body(), 1024).await?;
                assert_eq!(body, expected.to_string());
            }
            Ok(())
        }
    }
}
async fn usage(
    State(site): State<Workspace>,
    Extension(user): Extension<User>,
) -> ApiResult<Value> {
    crate::usage::summary(site, user.id)
        .await
        .map(Json)
        .map_err(|_| {
            tracing::error!("Could not load usage");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not load usage.".into(),
            )
        })
}

async fn status(
    #[cfg(feature = "microvm")] Extension(user): Extension<User>,
    #[cfg(feature = "microvm")] proxy: Option<axum::Extension<crate::proxy::Proxy>>,
) -> Json<Value> {
    #[cfg(feature = "microvm")]
    let vm = json!({"version":smolvm::VERSION,"status":crate::vm::status()});
    #[cfg(not(feature = "microvm"))]
    let vm = Value::Null;
    #[cfg(feature = "microvm")]
    let agent = crate::gateway::status();
    #[cfg(feature = "microvm")]
    let frame_src = proxy.map(|p| p.frame_src()).unwrap_or_default();
    #[cfg(not(feature = "microvm"))]
    let frame_src = "";
    #[cfg(not(feature = "microvm"))]
    let agent = json!({"ready":false,"reason":"This build does not include a coding agent."});
    #[allow(unused_mut)]
    let mut status = json!({"version":env!("CARGO_PKG_VERSION"),"sqlite":rusqlite::version(),"vm":vm,"agent":agent,"frameSrc":frame_src});
    #[cfg(feature = "microvm")]
    if crate::operations::admin(&user.id) {
        status["operations"] = json!(true);
    }
    Json(status)
}

// Serve regular blobs from the accepted commit, never live guest paths.
// Even direct navigation to a user-authored document gets an opaque origin.
async fn preview(
    Extension(auth): Extension<Auth>,
    State(site): State<Workspace>,
    Extension(reader): Extension<Reader>,
    Path((id, file)): Path<(MachineId, String)>,
    headers: axum::http::HeaderMap,
) -> Response {
    let host = headers[header::HOST].to_str().unwrap_or_default();
    let base = auth
        .origin()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("http://{host}"));
    let root = format!("{base}/api/preview/{id}/");
    let policy = format!(
        "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' {root}; style-src 'unsafe-inline' {root}; img-src data: blob: {root}; font-src data: {root}; base-uri 'none'; form-action 'none'; frame-ancestors 'self'"
    );
    let mime = mime_guess::from_path(&file).first_or_octet_stream();
    let body = match file.as_str() {
        "lumi/carbon.js" | "lumi/echarts.js" => {
            let path = format!("runtime/{}", &file["lumi/".len()..]);
            let Some(asset) = WEB.get_file(path) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            Body::from(asset.contents())
        }
        _ => {
            let missing = (
                StatusCode::NOT_FOUND,
                "This file isn't in the saved version.",
            );
            let commit = match database(move || site.accepted_commit(id)).await {
                Ok(Json(Some(commit))) => commit,
                Ok(Json(None)) => return missing.into_response(),
                Err(err) => return err.into_response(),
            };
            let query = Query::File { commit, path: file };
            match reader.read_source(id, query).await {
                Ok(Reply::File(Some(bytes))) => Body::from(bytes),
                Ok(Reply::File(None)) => return missing.into_response(),
                _ => return source_unavailable().into_response(),
            }
        }
    };
    (
        [
            (header::CONTENT_TYPE, mime.as_ref()),
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_SECURITY_POLICY, policy.as_str()),
        ],
        body,
    )
        .into_response()
}

async fn asset(uri: Uri) -> Response {
    let path = match uri.path() {
        "/" => "index.html",
        p => p.trim_start_matches('/'),
    };
    let Some(file) = WEB.get_file(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    (
        [
            (header::CONTENT_TYPE, mime.as_ref()),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        Body::from(file.contents()),
    )
        .into_response()
}

pub(super) fn authority(req: &Request) -> Option<axum::http::uri::Authority> {
    let h = req.headers();
    if req.method() == axum::http::Method::CONNECT
        || req.uri().authority().is_some()
        || !req.uri().path().starts_with('/')
        || h.get_all(header::HOST).iter().count() != 1
    {
        return None;
    }
    let host = h.get(header::HOST)?.to_str().ok()?;
    let authority: axum::http::uri::Authority = host.parse().ok()?;
    if host.contains('@') || (host.contains(':') && authority.port_u16().unwrap_or(0) == 0) {
        return None;
    }
    Some(authority)
}

// Refuse rebinding and cross-site requests, except for login navigations.
// No shell, arbitrary filesystem route or model credentials are exposed here.
async fn studio_request(Extension(auth): Extension<Auth>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|s| s.to_str().ok())
        .unwrap_or_default();
    let hosted = auth.origin().is_some_and(|s| s.starts_with("https://"));
    let scheme = if hosted { "https" } else { "http" };
    let base = format!("{scheme}://{host}");
    let valid_host = authority(&req).is_some_and(|h| {
        if hosted {
            auth.origin() == Some(base.as_str())
        } else {
            matches!(h.host(), "127.0.0.1" | "localhost")
        }
    });
    if hosted && !req.method().is_safe() && !headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Opaque previews request classic scripts, styles and images cross-site.
    // Only read-only preview assets accept those subresource requests.
    let preview_asset = req.method() == axum::http::Method::GET
        && req.uri().path().starts_with("/api/preview/")
        && headers.get("sec-fetch-dest").is_some_and(|dest| {
            matches!(dest.as_bytes(), b"script" | b"style" | b"image" | b"font")
        });
    let foreign = headers.get(header::ORIGIN).is_some_and(|v| *v != base)
        || headers
            .get("sec-fetch-site")
            .is_some_and(|v| v == "cross-site" || (hosted && v == "same-site"));
    let navigation = req.method() == axum::http::Method::GET
        && auth.origin().is_some()
        && !headers.contains_key(header::ORIGIN)
        && headers
            .get("sec-fetch-dest")
            .is_none_or(|v| v == "document")
        && (matches!(req.uri().path(), "/" | "/auth/callback" | "/auth/login")
            || req.uri().path().starts_with("/auth/app/"));
    if !valid_host || (foreign && !preview_asset && !navigation) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(origin) = auth.origin()
        && origin != base
    {
        if req.method() == axum::http::Method::GET && req.uri().path() == "/" {
            return axum::response::Redirect::to(&format!("{origin}/")).into_response();
        }
        return StatusCode::FORBIDDEN.into_response();
    }
    let private = req.uri().path().starts_with("/api/") || req.uri().path().starts_with("/auth/");
    let callback = req.uri().path() == "/auth/callback";
    #[cfg(feature = "microvm")]
    let frame_src = req
        .extensions()
        .get::<crate::proxy::Proxy>()
        .map(|p| p.frame_src())
        .unwrap_or_default();
    #[cfg(not(feature = "microvm"))]
    let frame_src = "";
    let mut response = next.run(req).await;
    if private {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    if callback {
        response.headers_mut().insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
    }
    let policy = response
        .headers_mut()
        .entry(header::CONTENT_SECURITY_POLICY);
    policy.or_insert_with(|| {
        let value = format!(
            "default-src 'self'; frame-src 'self' {frame_src}; style-src 'self' 'unsafe-inline'; \
             img-src 'self' data:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'"
        );
        HeaderValue::from_str(&value).expect("internal preview policy")
    });
    response
}

fn router(site: Workspace, auth: Auth) -> Router {
    let project = Router::new()
        .route("/versions", get(versions))
        .route("/versions/{number}", get(diff))
        .route("/app", get(app));
    #[cfg(feature = "microvm")]
    let project = project
        .route("/forwards", get(projects::forwards))
        .route(
            "/services",
            get(projects::services).post(projects::service_action),
        )
        .route("/publication", get(projects::publication))
        .route(
            "/deployments",
            get(projects::deployments).post(projects::deploy),
        )
        .route("/deployments/{attempt}", get(projects::deployment))
        .route("/releases", get(projects::releases))
        .route("/publish", post(projects::publish))
        .route("/unpublish", post(projects::unpublish))
        .route("/runtime", get(projects::runtime).post(projects::command))
        .route("/fork", post(projects::fork))
        .route("/undo", post(projects::undo))
        .route("/versions/{number}/restore", post(projects::restore))
        .route("/agent", post(crate::agent::start));
    let routes = Router::new()
        .nest("/api/projects/{id}", project)
        .route("/api/preview/{id}/{*file}", get(preview))
        .route_layer(middleware::from_fn_with_state(site.clone(), auth::owner));
    #[cfg(feature = "microvm")]
    let routes = routes
        .merge(crate::connections::router())
        .merge(crate::operations::router())
        .route("/api/network", get(projects::network))
        .route(
            "/api/network/policy",
            axum::routing::put(projects::set_port_policy),
        )
        .route("/api/network/requests/{id}", post(projects::review_port))
        .route("/api/published", get(projects::catalog));
    let routes = routes
        .route("/api/status", get(status))
        .route("/api/usage", get(usage))
        .route("/api/projects", get(list).post(create).put(update))
        .route_layer(middleware::from_fn(auth::require));
    #[cfg(feature = "microvm")]
    let routes = routes.route("/auth/app/{id}", get(auth::launch));
    routes
        .route("/auth/login", get(auth::login))
        .route("/auth/callback", get(auth::callback))
        .route("/auth/logout", post(auth::logout))
        .route("/api/session", get(auth::session))
        .fallback(get(asset))
        .with_state(site)
        .layer(DefaultBodyLimit::max(32768))
        .layer(middleware::from_fn(studio_request))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(Extension(auth))
        .layer(middleware::from_fn(crate::telemetry::studio))
}

pub async fn serve(site: Workspace, config: crate::hosting::Config) -> Result<()> {
    // Only one server may manage a given set of VM disks and leases.
    let owner = std::fs::File::open(site.root())?;
    owner.try_lock().map_err(|e| {
        anyhow::anyhow!("Cannot lock the workspace. Is Lumi already serving this folder? {e}")
    })?;
    if let Some(hosted) = &config.hosted {
        hosted.log_routes();
    }
    let auth = Auth::configure(&site, &config).await?;
    let port = config.listen.port();
    let sign_in = auth.origin().is_some();
    // Dropping the guard interrupts guest streams on both app listeners.
    let draining = tokio_util::sync::CancellationToken::new();
    let shutdown = draining.clone().drop_guard();
    #[cfg(feature = "microvm")]
    let (listener, legacy) = if config.hosted.is_some() {
        (tokio::net::TcpListener::bind(config.listen).await?, None)
    } else {
        crate::proxy::bind(site.root(), port).await?
    };
    #[cfg(not(feature = "microvm"))]
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    #[cfg(feature = "microvm")]
    let (pool, readiness) = {
        let monitor = crate::monitor::bind().await?;
        let mut reserved = Vec::new();
        if config.hosted.is_some() {
            reserved.push(listener.local_addr()?.port());
        }
        if let Some(admin) = &monitor {
            reserved.push(admin.port);
        }
        let limit = std::env::var_os("LUMI_MAX_RUNNING_MACHINES")
            .map(|v| v.to_string_lossy().parse())
            .transpose()
            .context("Invalid LUMI_MAX_RUNNING_MACHINES.")?;
        let forwards = crate::machines::Forwards::load(reserved)?;
        let pool = crate::machines::Pool::new(site.clone(), forwards)
            .with_agent_privileges(config.agent_privileges)
            .with_limit(limit)?;
        let readiness = crate::monitor::start(monitor, &site, pool.clone(), draining.clone());
        (pool, readiness)
    };
    #[cfg(feature = "microvm")]
    let routes = {
        let resolver = pool.clone();
        let studio = router(site, auth.clone()).layer(axum::Extension(pool.clone()));
        let routes = crate::proxy::routes(
            studio,
            listener.local_addr()?.port(),
            legacy,
            auth,
            draining.clone(),
            move |id| {
                let resolver = resolver.clone();
                async move { resolver.resolve(id).await }
            },
        )
        .await?;
        crate::operations::start_journal(pool.clone());
        pool.launch().await?;
        let board = crate::operations::start(pool.clone())?;
        readiness.store(true, std::sync::atomic::Ordering::Release);
        routes.layer(Extension(board))
    };
    #[cfg(not(feature = "microvm"))]
    let routes = router(site.clone(), auth).layer(Extension(site));
    tracing::info!(
        port = listener.local_addr()?.port(),
        sign_in,
        agent_privileges = ?config.agent_privileges,
        "Workspace ready"
    );
    let url = config
        .origin
        .unwrap_or(format!("http://{}", listener.local_addr()?));
    println!("Lumi is ready at {url}");
    let server = axum::serve(
        listener,
        routes.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! { _=tokio::signal::ctrl_c()=>(),_=term.recv()=>() }
        tracing::info!("Shutting down Lumi");
        drop(shutdown);
    })
    .into_future();
    tokio::pin!(server);
    // A stalled HTTP client must not use up the service manager's entire
    // shutdown window. The VM pool still needs to persist routes and stop VMs.
    let result = tokio::select! {
        result = &mut server => result,
        _ = draining.cancelled() => {
            match tokio::time::timeout(std::time::Duration::from_secs(5), &mut server).await {
                Ok(result) => result,
                Err(_) => {
                    tracing::warn!("Timed out draining HTTP connections");
                    Ok(())
                }
            }
        }
    };
    #[cfg(feature = "microvm")]
    {
        pool.shutdown().await;
        crate::operations::flush().await;
    }
    result?;
    tracing::info!("Lumi stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    #[cfg(feature = "microvm")]
    #[tokio::test]
    async fn local_workspaces_cannot_publish_without_sign_in() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let project = site.create(Brief {
            title: "Notes".into(),
            description: String::new(),
            starter: crate::store::Starter::Blank,
        })?;
        let pool = crate::machines::Pool::new(site.clone(), Default::default());
        let routes = router(site, Auth::default()).layer(Extension(pool));
        let path = format!("/api/projects/{}", project.id);
        for (method, uri) in [
            ("GET", "/api/published".to_owned()),
            ("GET", format!("{path}/forwards")),
            ("GET", format!("{path}/publication")),
            ("GET", format!("{path}/deployments")),
            ("GET", format!("{path}/deployments/example")),
            ("GET", format!("{path}/releases")),
            ("POST", format!("{path}/deployments")),
            ("POST", format!("{path}/publish")),
            ("POST", format!("{path}/unpublish")),
        ] {
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header("Host", "127.0.0.1:7842")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"revision":1}"#))?;
            assert_eq!(
                routes.clone().oneshot(req).await?.status(),
                StatusCode::FORBIDDEN
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn only_local_requests_and_known_assets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let router = router(Workspace::open(dir.path())?, Auth::default());
        for (host, origin, url, status) in [
            ("127.0.0.1:7842", "http://127.0.0.1:7842", "/", 200),
            ("localhost", "http://localhost", "/api/projects", 200),
            ("localhost", "http://localhost", "/api/unknown", 404),
            ("other.test", "http://other.test", "/api/projects", 403),
            ("localhost", "https://example.org", "/api/projects", 403),
            ("localhost", "http://localhost", "/../Cargo.toml", 404),
        ] {
            let req = Request::builder()
                .uri(url)
                .header("Host", host)
                .header("Origin", origin)
                .body(Body::empty())?;
            assert_eq!(router.clone().oneshot(req).await?.status().as_u16(), status);
        }
        Ok(())
    }

    #[tokio::test]
    async fn previews_are_sandboxed_and_cannot_call_host_tools() -> Result<()> {
        use crate::store::{App, Starter};
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let draft = site.create(Brief {
            title: "Example".into(),
            description: String::new(),
            starter: Starter::Blank,
        })?;
        let id = draft.id;
        let app = App {
            commit: Some("a".repeat(40)),
            ready: true,
            ..Default::default()
        };
        site.finish_turn(draft, &app)?;
        #[cfg(feature = "microvm")]
        let reader = Reader::new(site.clone(), Default::default());
        #[cfg(not(feature = "microvm"))]
        let reader = site.clone();
        let routes = router(site, Auth::default()).layer(Extension(reader));
        let local = |path: &str| {
            Request::builder()
                .uri(path)
                .header("Host", "127.0.0.1:7842")
        };
        for (path, status) in [
            (format!("/api/projects/{id}/versions"), 200),
            (format!("/api/projects/{id}/versions/1"), 503),
            (format!("/api/projects/{id}/versions/2"), 404),
            (
                format!("/api/preview/{}/lumi/carbon.js", MachineId::ephemeral()),
                404,
            ),
        ] {
            let response = routes
                .clone()
                .oneshot(local(&path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), status, "{path}");
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
        let req = local(&format!("/api/preview/{id}/lumi/carbon.js")).body(Body::empty())?;
        let page = routes.clone().oneshot(req).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let policy = page.headers()[header::CONTENT_SECURITY_POLICY].to_str()?;
        assert!(policy.contains("sandbox allow-scripts;"));
        assert!(!policy.contains("allow-same-origin"));
        assert!(policy.contains(&format!("/api/preview/{id}/")));
        for (path, status) in [
            (format!("/api/preview/{id}/lumi/echarts.js"), 200),
            // A missing disk cannot be reconstructed from host metadata.
            (format!("/api/preview/{id}/index.html"), 503),
            (
                format!("/api/preview/{}/main.js", MachineId::ephemeral()),
                404,
            ),
            (format!("/api/projects/{id}/app"), 403),
            ("/api/status".into(), 403),
        ] {
            let req = local(&path)
                .header("Origin", "null")
                .header("Sec-Fetch-Dest", "script")
                .body(Body::empty())?;
            assert_eq!(routes.clone().oneshot(req).await?.status().as_u16(), status);
        }
        let req = local(&format!("/api/projects/{id}/agent"))
            .method("POST")
            .header("Origin", "null")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"revision":2,"prompt":"edit"}"#))?;
        assert_eq!(routes.oneshot(req).await?.status(), StatusCode::FORBIDDEN);
        Ok(())
    }
}
