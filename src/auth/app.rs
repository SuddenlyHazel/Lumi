use super::*;
use axum::http::{HeaderValue, Method};
use sha2::{Digest, Sha256};
use tokio_util::sync::{CancellationToken, DropGuard};

const MAX_LINKS: usize = 1024;
const APP: &str = "__Host-lumi-app";

/// A short opaque handle carries a destination across domains. Only the host
/// knows the path, and only this machine can consume the handle.
pub(super) struct Link {
    project: MachineId,
    target: String,
    app_cookie: Option<String>,
    pub(super) expires: Instant,
}

fn destination(uri: &axum::http::Uri) -> Option<String> {
    let target = uri.path_and_query()?.as_str();
    let path = uri.path().to_ascii_lowercase();
    if target.len() > 4096
        || !path.starts_with('/')
        || path.starts_with("//")
        || path.contains(['\\', '#'])
        || path.starts_with("/lumi/_session")
        || ["%2f", "%5c", "%25", "%2e", "%00", "%0d", "%0a"]
            .iter()
            .any(|s| path.contains(s))
        || path.split('/').any(|part| matches!(part, "." | ".."))
        || target.split('%').skip(1).any(|s| {
            !s.as_bytes()
                .get(..2)
                .is_some_and(|b| b.iter().all(u8::is_ascii_hexdigit))
        })
    {
        return None;
    }
    Some(target.to_owned())
}

#[derive(Deserialize)]
pub struct Launch {
    link: Option<String>,
}

pub(super) struct Ticket {
    target: String,
    pub(super) grant: Grant,
    pub(super) expires: Instant,
}

pub(super) struct Grant {
    pub(super) session: String,
    project: MachineId,
    revoke: DropGuard,
}

impl Session {
    fn grant(&self, session: String, project: MachineId) -> Grant {
        // Logout ends every grant. Revoking one app leaves its siblings alive.
        Grant {
            session,
            project,
            revoke: self.revoke.token().child_token().drop_guard(),
        }
    }
}

// Sign-in happens in a top-level tab. Allow the studio to frame only this
// static recovery message, both at launch and if an open preview expires.
fn expired_preview(p: &Provider) -> Response {
    let policy = format!("default-src 'none'; frame-ancestors {}", p.origin);
    (
        StatusCode::UNAUTHORIZED,
        [
            (header::CONTENT_SECURITY_POLICY, policy.as_str()),
            (header::CACHE_CONTROL, "no-store"),
        ],
        "Your session expired. Choose “Open app in new tab” to sign in, then come back and choose “Reload app”.",
    )
        .into_response()
}

pub async fn launch(
    Extension(auth): Extension<Auth>,
    State(site): State<Workspace>,
    Extension(proxy): Extension<crate::proxy::Proxy>,
    Path(id): Path<MachineId>,
    Query(Launch { link }): Query<Launch>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let Some(p) = &auth.0 else {
        return Err(StatusCode::NOT_FOUND);
    };
    if let Some(key) = &link
        && !p
            .sessions()
            .links
            .get(key)
            .is_some_and(|l| l.project == id && l.app_cookie.is_none())
    {
        return Err(StatusCode::GONE);
    }
    let Some(user) = auth.user(&headers) else {
        if headers.get("sec-fetch-dest").is_some_and(|v| v == "iframe") {
            return Ok(expired_preview(p));
        }
        return Ok(begin(p, Some((id, link))));
    };
    let target = match link {
        Some(key) => {
            p.sessions()
                .links
                .remove(&key)
                .filter(|l| l.project == id && l.app_cookie.is_none())
                .ok_or(StatusCode::GONE)?
                .target
        }
        None => "/".to_owned(),
    };
    let session = cookie(&headers, p.cookie_name(SESSION))
        .ok_or(StatusCode::UNAUTHORIZED)?
        .to_owned();
    let ticket = token();
    // Register before checking access so an unpublish racing the database
    // read can revoke this ticket too. Never disclose it until authorized.
    {
        let mut sessions = p.sessions();
        let parent = sessions
            .studio
            .get(&session)
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let grant = parent.grant(session, id);
        sessions.tickets.insert(
            ticket.clone(),
            Ticket {
                target,
                grant,
                expires: Instant::now() + Duration::from_secs(30),
            },
        );
    }
    let allowed = tokio::task::spawn_blocking(move || -> Result<bool> {
        Ok(site.owns(id, &user.id)? || site.is_published(id)?)
    })
    .await;
    if !matches!(allowed, Ok(Ok(true))) {
        p.sessions().tickets.remove(&ticket);
        return Err(if matches!(allowed, Ok(Ok(false))) {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        });
    }
    tracing::debug!(project_id = %id, "App launch authorized");
    Ok(Redirect::to(&format!("{}lumi/_session?ticket={ticket}", proxy.url(id))).into_response())
}

fn redeem(p: &Provider, id: MachineId, req: &Request) -> Response {
    let reject = |reason: &'static str| {
        tracing::warn!(project_id = %id, reason, "App launch rejected");
        (
            StatusCode::UNAUTHORIZED,
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::REFERRER_POLICY, "no-referrer"),
            ],
            "This sign-in link has expired. Open the app from Lumi to sign in again.",
        )
            .into_response()
    };
    // Confirm that the browser stored the cookie before navigating. A
    // blocked cookie must not produce an endless app → studio → app loop.
    if let Some(key) = req.uri().query().and_then(|q| q.strip_prefix("finish=")) {
        let mut sessions = p.sessions();
        let Some(link) = sessions.links.remove(key) else {
            return reject("expired_launch");
        };
        let Some(expected) = link.app_cookie else {
            return reject("invalid_launch");
        };
        if id != link.project
            || cookie(req.headers(), APP) != Some(&expected)
            || !sessions
                .apps
                .get(&expected)
                .is_some_and(|grant| grant.project == id)
        {
            return (
                StatusCode::UNAUTHORIZED,
                "Allow cookies for this app, then open it again from Lumi.",
            )
                .into_response();
        }
        return (
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::REFERRER_POLICY, "origin"),
            ],
            Redirect::to(&link.target),
        )
            .into_response();
    }
    let Some(key) = req.uri().query().and_then(|s| s.strip_prefix("ticket=")) else {
        return reject("missing_ticket");
    };
    let mut s = p.sessions();
    let Some(Ticket { grant, target, .. }) = s.tickets.remove(key) else {
        drop(s);
        return reject("invalid_or_expired_ticket");
    };
    if grant.project != id {
        drop(s);
        tracing::warn!(project_id = %id, reason = "project_mismatch", "App launch rejected");
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(parent) = s.studio.get(&grant.session) else {
        drop(s);
        return reject("expired_session");
    };
    let ttl = parent
        .expires
        .saturating_duration_since(Instant::now())
        .as_secs();
    let key = s
        .apps
        .iter()
        .find(|(_, g)| g.session == grant.session && g.project == id)
        .map_or_else(token, |(k, _)| k.clone());
    s.apps.entry(key.clone()).or_insert(grant);
    let target = if p.hosted.is_some() {
        if s.links.len() >= MAX_LINKS {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        }
        let finish = token();
        s.links.insert(
            finish.clone(),
            Link {
                project: id,
                target,
                app_cookie: Some(key.clone()),
                expires: Instant::now() + Duration::from_secs(30),
            },
        );
        format!("/lumi/_session?finish={finish}")
    } else {
        target
    };
    drop(s);
    tracing::debug!(project_id = %id, "App session established");
    let mut response = Redirect::to(&target).into_response();
    let cookie = Cookie::build((APP, key))
        .secure(true)
        .same_site(SameSite::None)
        .partitioned(true);
    set_cookie(&mut response, cookie, ttl);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
        .headers_mut()
        .insert(header::REFERRER_POLICY, HeaderValue::from_static("origin"));
    response
}

#[derive(Clone)]
pub struct AppAccess {
    id: Option<String>,
    name: String,
    revoke: Option<(CancellationToken, Instant)>,
}

impl AppAccess {
    pub async fn closed(self) {
        let Some((revoke, until)) = self.revoke else {
            return std::future::pending::<()>().await;
        };
        tokio::select! {
            _ = revoke.cancelled() => (),
            _ = tokio::time::sleep_until(until.into()) => (),
        }
    }

    // Preserve app-owned cookies while removing all Lumi credentials, including
    // duplicates. Set the verified identity only after filtering hop headers.
    pub fn apply(&self, h: &mut HeaderMap) {
        let cookies = cookies(h)
            .filter(|c| !reserved(c.name()))
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join("; ");
        h.remove(header::COOKIE);
        if !cookies.is_empty()
            && let Ok(value) = cookies.parse()
        {
            h.insert(header::COOKIE, value);
        }
        h.retain(|name, _| !name.as_str().replace('_', "-").starts_with("x-lumi-"));
        if let Some(id) = &self.id {
            h.insert("x-lumi-user-id", HeaderValue::from_str(id).unwrap());
        }
    }

    pub fn allows_cookie(raw: &str) -> bool {
        // Inspect every name/value pair, including empty or repeated Domain
        // attributes that a parsed Set-Cookie could discard.
        let mut fields = Cookie::split_parse(raw);
        matches!(fields.next(), Some(Ok(c)) if !reserved(c.name()))
            && !fields
                .flatten()
                .any(|c| c.name().eq_ignore_ascii_case("domain"))
    }
}

fn reserved(name: &str) -> bool {
    matches!(
        name.trim(),
        APP | SESSION | BINDING | HOST_SESSION | HOST_BINDING
    )
}

/// Only document navigations can start sign-in. In particular a fetch or
/// WebSocket should see an authorization failure instead of login HTML.
fn unauthenticated(p: &Provider, s: &mut Sessions, id: MachineId, req: &Request) -> Response {
    let headers = req.headers();
    let dest = headers.get("sec-fetch-dest");
    if dest.is_some_and(|v| v == "iframe") {
        return expired_preview(p);
    }
    if req.method() != Method::GET
        || !dest.is_some_and(|v| v == "document")
        || headers
            .get("sec-fetch-mode")
            .is_some_and(|v| v != "navigate")
        || (req.uri().path() != "/" && p.hosted.is_none())
    {
        return (
            StatusCode::UNAUTHORIZED,
            "Open this app from Lumi to sign in.",
        )
            .into_response();
    }
    let mut url = format!("{}/auth/app/{id}", p.origin);
    if p.hosted.is_some() {
        let Some(target) = destination(req.uri()) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        if s.links.len() >= MAX_LINKS {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        }
        let key = token();
        s.links.insert(
            key.clone(),
            Link {
                project: id,
                app_cookie: None,
                target,
                expires: Instant::now() + Duration::from_mins(10),
            },
        );
        url.push_str("?link=");
        url.push_str(&key);
    }
    (
        [
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Redirect::to(&url),
    )
        .into_response()
}

impl Auth {
    pub fn revoke_app(&self, id: MachineId) {
        if let Some(p) = &self.0 {
            let mut sessions = p.sessions();
            sessions.links.retain(|_, l| l.project != id);
            sessions.tickets.retain(|_, t| t.grant.project != id);
            sessions.apps.retain(|_, grant| grant.project != id);
        }
    }

    pub fn app(&self, id: MachineId, req: &Request) -> Result<AppAccess, Response> {
        let access = if let Some(p) = &self.0 {
            if req.uri().path() == "/lumi/_session" && req.method() == Method::GET {
                return Err(redeem(p, id, req));
            }
            let mut s = p.sessions();
            let session = cookie(req.headers(), APP)
                .and_then(|key| s.apps.get(key))
                .filter(|g| g.project == id)
                .and_then(|g| Some((g, s.studio.get(&g.session)?)));
            let Some((grant, parent)) = session else {
                return Err(unauthenticated(p, &mut s, id, req));
            };
            let digest = Sha256::new()
                .chain_update(id.as_bytes())
                .chain_update(parent.user.id.as_bytes())
                .finalize();
            AppAccess {
                id: Some(hex::encode(digest)),
                name: parent.user.name.clone(),
                revoke: Some((grant.revoke.token().clone(), parent.expires)),
            }
        } else {
            AppAccess {
                id: None,
                name: "Local user".into(),
                revoke: None,
            }
        };
        if req.uri().path() == "/lumi/auth/me" {
            if req.method() != Method::GET {
                return Err(StatusCode::METHOD_NOT_ALLOWED.into_response());
            }
            return Err(([(header::CACHE_CONTROL,"no-store"),(header::X_CONTENT_TYPE_OPTIONS,"nosniff")],
                Json(json!({"id":access.id.as_deref().unwrap_or("local"),"name":access.name,"authenticated":access.id.is_some()}))).into_response());
        }
        Ok(access)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revoking_one_grant_preserves_siblings_until_logout() {
        let session = Session {
            user: User::local(),
            expires: Instant::now() + Duration::from_secs(60),
            revoke: CancellationToken::new().drop_guard(),
        };
        let first = session.grant("session".into(), MachineId::ephemeral());
        let second = session.grant("session".into(), MachineId::ephemeral());
        let first_stream = first.revoke.token().clone();
        drop(first);
        assert!(first_stream.is_cancelled());
        assert!(!second.revoke.token().is_cancelled());
        drop(session);
        assert!(second.revoke.token().is_cancelled());
    }

    #[test]
    fn links_stay_on_one_app() {
        for path in [
            "//other.test/x",
            "/a/%2Fbad",
            "/x%5c",
            "/lumi/_session",
            "/a/../b",
            "/%252f",
            "/bad%",
        ] {
            assert_eq!(destination(&path.parse().unwrap()), None);
        }
        let ok = "/reports/last%20week?from=foo%2Fbar";
        assert_eq!(destination(&ok.parse().unwrap()).as_deref(), Some(ok));
    }

    #[test]
    fn only_app_cookies_and_verified_identity_reach_the_backend() {
        let mut h = HeaderMap::new();
        h.append(
            header::COOKIE,
            HeaderValue::from_static("theme=dark; __Host-lumi-app=private; lumi-session=private"),
        );
        h.append(
            header::COOKIE,
            HeaderValue::from_static("lumi-login=private; filter=open"),
        );
        h.insert("x-lumi-user-id", HeaderValue::from_static("untrusted"));
        h.insert("x_lumi_user_id", HeaderValue::from_static("untrusted"));
        h.insert("x-lumi-test", HeaderValue::from_static("untrusted"));
        let mut access = AppAccess {
            id: Some("verified".into()),
            name: "Alice".into(),
            revoke: None,
        };
        access.apply(&mut h);
        assert_eq!(h[header::COOKIE], "theme=dark; filter=open");
        assert_eq!(h["x-lumi-user-id"], "verified");
        assert!(!h.contains_key("x_lumi_user_id"));
        assert!(!h.contains_key("x-lumi-test"));
        assert!(!AppAccess::allows_cookie("__Host-lumi-app=value; Path=/"));
        assert!(!AppAccess::allows_cookie(
            "theme=dark; DoMaIn = .example.org"
        ));
        assert!(!AppAccess::allows_cookie("theme=dark; Domain="));
        assert!(!AppAccess::allows_cookie("invalid"));
        assert!(AppAccess::allows_cookie("theme=dark; Path=/; HttpOnly"));
        access.id = None;
        access.apply(&mut h);
        assert!(!h.contains_key("x-lumi-user-id"));
    }
}
