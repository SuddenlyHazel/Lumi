//! Studio sessions live only on the host. An app origin exchanges a one-use
//! launch ticket for an independent, project-scoped cookie. No provider token,
//! studio credential or launch ticket reaches project code.
pub use crate::oidc::Identity as User;
use crate::oidc::{Oidc, Pending};
use crate::prelude::*;
use axum::{
    Extension, Json,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};
use cookie::{Cookie, CookieBuilder, SameSite};
use std::{
    collections::{HashMap, hash_map::Entry},
    env, fs,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tracing::Instrument;

const SESSION: &str = "lumi-session";
const BINDING: &str = "lumi-login";
const HOST_SESSION: &str = "__Host-lumi-session";
const HOST_BINDING: &str = "__Host-lumi-login";
const LIFETIME: u64 = 12 * 3600;

impl User {
    fn local() -> Self {
        Self {
            id: "local".into(),
            name: "Local user".into(),
            username: None,
            email: None,
        }
    }
}

struct Session {
    user: User,
    expires: Instant,
    #[cfg(feature = "microvm")]
    revoke: tokio_util::sync::DropGuard,
}

struct Attempt {
    binding: String,
    pending: Pending,
    expires: Instant,
    project: Option<(MachineId, Option<String>)>,
}

#[derive(Default)]
struct Sessions {
    attempts: HashMap<String, Attempt>,
    studio: HashMap<String, Session>,
    #[cfg(feature = "microvm")]
    links: HashMap<String, app::Link>,
    #[cfg(feature = "microvm")]
    tickets: HashMap<String, Ticket>,
    #[cfg(feature = "microvm")]
    apps: HashMap<String, Grant>,
}

struct Provider {
    oidc: Oidc,
    origin: String,
    hosted: Option<Arc<crate::hosting::Hosted>>,
    sessions: Mutex<Sessions>,
}

impl Provider {
    fn cookie_name(&self, name: &'static str) -> &'static str {
        match (self.hosted.is_some(), name) {
            (true, SESSION) => HOST_SESSION,
            (true, BINDING) => HOST_BINDING,
            _ => name,
        }
    }

    fn set_cookie(&self, res: &mut Response, name: &'static str, value: &str, ttl: u64) {
        let cookie = Cookie::build((self.cookie_name(name), value))
            .secure(self.hosted.is_some())
            .same_site(SameSite::Lax);
        set_cookie(res, cookie, ttl);
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, Sessions> {
        let mut s = self.sessions.lock().expect("session lock");
        let now = Instant::now();
        s.attempts.retain(|_, v| v.expires > now);
        s.studio.retain(|_, v| v.expires > now);
        #[cfg(feature = "microvm")]
        {
            s.links.retain(|_, v| v.expires > now);
            let Sessions {
                studio,
                apps,
                tickets,
                ..
            } = &mut *s;
            tickets.retain(|_, v| v.expires > now && studio.contains_key(&v.grant.session));
            apps.retain(|_, v| studio.contains_key(&v.session));
        }
        s
    }
}

#[derive(Clone, Default)]
pub struct Auth(Option<Arc<Provider>>);

impl Auth {
    pub async fn configure(site: &Workspace, config: &crate::hosting::Config) -> Result<Self> {
        let fields = [
            "LUMI_OIDC_ISSUER",
            "LUMI_OIDC_CLIENT_ID",
            "LUMI_OIDC_CLIENT_SECRET_FILE",
            "LUMI_PUBLIC_URL",
        ];
        if fields.iter().all(|name| env::var_os(name).is_none()) {
            let personal: bool = site.connect()?.query_row(
                "SELECT EXISTS(SELECT 1 FROM project_owners)",
                [],
                |r| r.get(0),
            )?;
            ensure!(
                !personal,
                "This workspace contains private projects. Restore its OpenID Connect settings to serve it."
            );
            return Ok(Self::default());
        }
        let [issuer, client, secret_file, _] = fields.map(|n| env::var(n).unwrap_or_default());
        let origin = config
            .origin
            .as_deref()
            .context("Set LUMI_PUBLIC_URL for sign-in.")?;
        let secret =
            fs::read_to_string(secret_file).context("Cannot read LUMI_OIDC_CLIENT_SECRET_FILE.")?;
        let discovery = crate::telemetry::correlate(tracing::info_span!(
            "oidc.discovery",
            trace_id = tracing::field::Empty
        ));
        let oidc = async {
            Oidc::discover(
                &issuer,
                &client,
                secret.trim(),
                &format!("{origin}/auth/callback"),
            )
            .await
            .inspect_err(|_| tracing::error!("OIDC discovery failed"))
        }
        .instrument(discovery)
        .await?;
        Ok(Self(Some(Arc::new(Provider {
            oidc,
            origin: origin.into(),
            hosted: config.hosted.clone(),
            sessions: Mutex::default(),
        }))))
    }

    #[cfg(feature = "microvm")]
    pub fn hosted(&self) -> Option<&Arc<crate::hosting::Hosted>> {
        self.0.as_ref()?.hosted.as_ref()
    }

    pub fn origin(&self) -> Option<&str> {
        self.0.as_ref().map(|p| p.origin.as_str())
    }

    fn user(&self, headers: &HeaderMap) -> Option<User> {
        let Some(p) = &self.0 else {
            return Some(User::local());
        };
        let key = cookie(headers, p.cookie_name(SESSION))?;
        Some(p.sessions().studio.get(key)?.user.clone())
    }
}

fn cookies(headers: &HeaderMap) -> impl Iterator<Item = Cookie<'_>> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(Cookie::split_parse)
        .flatten()
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut matches = cookies(headers).filter(|c| c.name() == name);
    let value = matches.next()?.value_raw()?;
    (matches.next().is_none() && !value.is_empty()).then_some(value)
}

fn set_cookie(response: &mut Response, cookie: CookieBuilder<'_>, ttl: u64) {
    let cookie = cookie
        .path("/")
        .http_only(true)
        .max_age(cookie::time::Duration::seconds(ttl as i64))
        .build();
    response
        .headers_mut()
        .append(header::SET_COOKIE, cookie.to_string().parse().unwrap());
}

fn token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub async fn session(Extension(auth): Extension<Auth>, headers: HeaderMap) -> Json<Value> {
    Json(json!({"enabled":auth.0.is_some(), "user":auth.user(&headers)}))
}

pub async fn require(Extension(auth): Extension<Auth>, mut req: Request, next: Next) -> Response {
    let Some(user) = auth.user(req.headers()) else {
        return (StatusCode::UNAUTHORIZED, "Sign in to Lumi to continue.").into_response();
    };
    req.extensions_mut().insert(user);
    next.run(req).await
}

pub async fn check_owner(site: Workspace, user: User, id: MachineId) -> Result<(), StatusCode> {
    match tokio::task::spawn_blocking(move || site.owns(id, &user.id)).await {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => {
            tracing::debug!(project_id = %id, "Project unavailable to this session");
            Err(StatusCode::NOT_FOUND)
        }
        _ => {
            tracing::error!(project_id = %id, "Project ownership check failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

pub async fn owner(
    State(site): State<Workspace>,
    Extension(user): Extension<User>,
    Path(params): Path<HashMap<String, String>>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let id = params
        .get("id")
        .and_then(|v| v.parse().ok())
        .ok_or(StatusCode::NOT_FOUND)?;
    tracing::Span::current().record("project_id", tracing::field::display(id));
    check_owner(site, user, id).await?;
    Ok(next.run(req).await)
}

fn begin(p: &Provider, project: Option<(MachineId, Option<String>)>) -> Response {
    let app_launch = project.is_some();
    let login = p.oidc.begin();
    let binding = token();
    let mut s = p.sessions();
    if s.attempts.len() >= 512 {
        drop(s);
        tracing::warn!(reason = "too_many_attempts", "OIDC sign-in rejected");
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    s.attempts.insert(
        login.state,
        Attempt {
            binding: binding.clone(),
            pending: login.pending,
            expires: Instant::now() + Duration::from_mins(10),
            project,
        },
    );
    drop(s);
    tracing::info!(app_launch, "OIDC sign-in started");
    let mut res = Redirect::to(&login.url).into_response();
    p.set_cookie(&mut res, BINDING, &binding, 600);
    res
}

pub async fn login(Extension(auth): Extension<Auth>) -> Response {
    match &auth.0 {
        None => Redirect::to("/").into_response(),
        Some(p) => begin(p, None),
    }
}

#[derive(Deserialize)]
pub struct Callback {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
}

pub async fn callback(
    Extension(auth): Extension<Auth>,
    headers: HeaderMap,
    Query(q): Query<Callback>,
) -> Response {
    let Some(p) = &auth.0 else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Sign-in failures also redirect. Only log a fixed category, never the
    // callback parameters or the provider's error text.
    let fail = |reason: &'static str| {
        tracing::warn!(reason, "OIDC sign-in failed");
        Redirect::to("/?signin=failed").into_response()
    };
    let (Some(state), Some(binding)) = (q.state, cookie(&headers, p.cookie_name(BINDING))) else {
        return fail("missing_login_context");
    };
    // Only the browser that started this attempt may consume it.
    let attempt = match p.sessions().attempts.entry(state) {
        Entry::Occupied(entry) if entry.get().binding == binding => entry.remove(),
        _ => return fail("invalid_or_expired_attempt"),
    };
    if q.error.is_some() {
        return fail("provider_error");
    }
    let Some(code) = q.code.filter(|s| !s.is_empty()) else {
        return fail("missing_code");
    };
    let Ok(user) = p
        .oidc
        .finish(code, attempt.pending)
        .instrument(tracing::info_span!("oidc.verify"))
        .await
    else {
        return fail("exchange_or_verification_failed");
    };
    let key = token();
    let mut s = p.sessions();
    if let Some(old) = cookie(&headers, p.cookie_name(SESSION)) {
        s.studio.remove(old);
    }
    s.studio.insert(
        key.clone(),
        Session {
            user,
            expires: Instant::now() + Duration::from_secs(LIFETIME),
            #[cfg(feature = "microvm")]
            revoke: tokio_util::sync::CancellationToken::new().drop_guard(),
        },
    );
    drop(s);
    tracing::info!(
        app_launch = attempt.project.is_some(),
        "OIDC sign-in completed"
    );
    let target = attempt.project.map_or_else(
        || "/".into(),
        |(id, link)| match link {
            Some(key) => format!("/auth/app/{id}?link={key}"),
            None => format!("/auth/app/{id}"),
        },
    );
    let mut res = Redirect::to(&target).into_response();
    p.set_cookie(&mut res, BINDING, "", 0);
    p.set_cookie(&mut res, SESSION, &key, LIFETIME);
    res
}

pub async fn logout(Extension(auth): Extension<Auth>, headers: HeaderMap) -> Response {
    if let Some(p) = &auth.0
        && let Some(key) = cookie(&headers, p.cookie_name(SESSION))
        && p.sessions().studio.remove(key).is_some()
    {
        tracing::info!("Studio session signed out");
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    if let Some(p) = &auth.0 {
        for name in [SESSION, BINDING] {
            p.set_cookie(&mut response, name, "", 0);
        }
    }
    response
}

#[cfg(feature = "microvm")]
mod app;
#[cfg(feature = "microvm")]
pub use app::{AppAccess, launch};
#[cfg(feature = "microvm")]
use app::{Grant, Ticket};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_cookie_must_be_unique_and_nonempty() {
        let mut h = HeaderMap::new();
        h.append(header::COOKIE, "lumi-session=; theme=dark".parse().unwrap());
        assert_eq!(cookie(&h, SESSION), None);
        h.append(header::COOKIE, "lumi-session=abc".parse().unwrap());
        assert_eq!(cookie(&h, SESSION), None);
        h.insert(
            header::COOKIE,
            "theme=dark; lumi-session=abc".parse().unwrap(),
        );
        assert_eq!(cookie(&h, SESSION), Some("abc"));
        h.append(header::COOKIE, "lumi-session=abc".parse().unwrap());
        assert_eq!(cookie(&h, SESSION), None);
    }
}
