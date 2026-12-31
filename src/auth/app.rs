use super::*;
use axum::http::Method;
use sha2::{Digest, Sha256};
use tokio::sync::watch;

const APP: &str = "__Host-lumi-app";

pub(super) struct Ticket {
    pub(super) grant: Grant,
    pub(super) expires: Instant,
}

pub(super) struct Grant {
    pub(super) session: String,
    project: MachineId,
    revoke: watch::Sender<()>,
}

pub async fn launch(
    Extension(auth): Extension<Auth>,
    State(site): State<Workspace>,
    Extension(proxy): Extension<crate::proxy::Proxy>,
    Path(id): Path<MachineId>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let Some(p) = &auth.0 else {
        return Err(StatusCode::NOT_FOUND);
    };
    let Some(user) = auth.user(&headers) else {
        return Ok(begin(p, Some(id)));
    };
    let session = cookie(&headers, SESSION)
        .ok_or(StatusCode::UNAUTHORIZED)?
        .to_owned();
    let ticket = token();
    // Register before checking access so an unpublish racing the database
    // read can revoke this ticket too. Never disclose it until authorized.
    p.sessions().tickets.insert(
        ticket.clone(),
        Ticket {
            grant: Grant {
                session,
                project: id,
                revoke: watch::channel(()).0,
            },
            expires: Instant::now() + Duration::from_secs(30),
        },
    );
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
        StatusCode::UNAUTHORIZED.into_response()
    };
    let Some(key) = req.uri().query().and_then(|s| s.strip_prefix("ticket=")) else {
        return reject("missing_ticket");
    };
    let mut s = p.sessions();
    let Some(Ticket { grant, .. }) = s.tickets.remove(key) else {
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
    drop(s);
    tracing::debug!(project_id = %id, "App session established");
    let mut response = Redirect::to("/").into_response();
    set_cookie(
        &mut response,
        APP,
        &key,
        ttl,
        "Secure; SameSite=None; Partitioned",
    );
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
    revoke: Option<(watch::Receiver<()>, Instant)>,
    app_revoke: Option<watch::Receiver<()>>,
}

impl AppAccess {
    pub async fn closed(self) {
        let (Some((mut revoke, until)), Some(mut app_revoke)) = (self.revoke, self.app_revoke)
        else {
            return std::future::pending::<()>().await;
        };
        tokio::select! {
            _ = revoke.changed() => (),
            _ = app_revoke.changed() => (),
            _ = tokio::time::sleep_until(until.into()) => (),
        }
    }

    // Preserve app-owned cookies while removing all Lumi credentials, including
    // duplicates. Set the verified identity only after filtering hop headers.
    pub fn apply(&self, h: &mut HeaderMap) {
        let cookies = h
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .map(str::trim)
            .filter(|s| s.split_once('=').is_some_and(|(name, _)| !reserved(name)))
            .collect::<Vec<_>>()
            .join("; ");
        h.remove(header::COOKIE);
        if !cookies.is_empty()
            && let Ok(value) = cookies.parse()
        {
            h.insert(header::COOKIE, value);
        }
        let remove: Vec<_> = h
            .keys()
            .filter(|k| k.as_str().replace('_', "-").starts_with("x-lumi-"))
            .cloned()
            .collect();
        for name in remove {
            h.remove(name);
        }
        if let Some(id) = &self.id {
            h.insert("x-lumi-user-id", HeaderValue::from_str(id).unwrap());
        }
    }

    pub fn reserved_cookie(raw: &str) -> bool {
        raw.split_once('=').is_none_or(|(name, _)| reserved(name))
    }
}

fn reserved(name: &str) -> bool {
    matches!(name.trim(), APP | SESSION | BINDING)
}

impl Auth {
    pub fn revoke_app(&self, id: MachineId) {
        if let Some(p) = &self.0 {
            let mut sessions = p.sessions();
            sessions.tickets.retain(|_, t| t.grant.project != id);
            sessions.apps.retain(|_, grant| grant.project != id);
        }
    }

    pub fn app(&self, id: MachineId, req: &Request) -> Result<AppAccess, Response> {
        let access = if let Some(p) = &self.0 {
            if req.uri().path() == "/lumi/_session" && req.method() == Method::GET {
                return Err(redeem(p, id, req));
            }
            let s = p.sessions();
            let session = cookie(req.headers(), APP)
                .and_then(|key| s.apps.get(key))
                .filter(|g| g.project == id)
                .and_then(|g| Some((g, s.studio.get(&g.session)?)));
            let Some((grant, parent)) = session else {
                if req.method() == Method::GET
                    && req
                        .headers()
                        .get("sec-fetch-dest")
                        .is_some_and(|v| v == "document")
                    && req.uri().path() == "/"
                {
                    return Err(
                        Redirect::to(&format!("{}/auth/app/{id}", p.origin)).into_response()
                    );
                }
                return Err((
                    StatusCode::UNAUTHORIZED,
                    "Open this app from Lumi to sign in.",
                )
                    .into_response());
            };
            let digest = Sha256::new()
                .chain_update(id.as_bytes())
                .chain_update(parent.user.id.as_bytes())
                .finalize();
            AppAccess {
                id: Some(hex::encode(digest)),
                name: parent.user.name.clone(),
                revoke: Some((parent.revoke.subscribe(), parent.expires)),
                app_revoke: Some(grant.revoke.subscribe()),
            }
        } else {
            AppAccess {
                id: None,
                name: "Local user".into(),
                revoke: None,
                app_revoke: None,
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
            app_revoke: None,
        };
        access.apply(&mut h);
        assert_eq!(h[header::COOKIE], "theme=dark; filter=open");
        assert_eq!(h["x-lumi-user-id"], "verified");
        assert!(!h.contains_key("x_lumi_user_id"));
        assert!(!h.contains_key("x-lumi-test"));
        assert!(AppAccess::reserved_cookie("__Host-lumi-app=value; Path=/"));
        access.id = None;
        access.apply(&mut h);
        assert!(!h.contains_key("x-lumi-user-id"));
    }
}
