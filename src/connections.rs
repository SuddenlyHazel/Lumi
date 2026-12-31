//! The studio stores an owner's connections and grants. Only the VM manager
//! asks for decrypted values. Chat and the studio see metadata exclusively.
use crate::prelude::*;
use crate::{auth::User, machines::Pool, project_error::ProjectError};
use axum::{
    Extension, Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    routing::{get, put},
};
use chacha20poly1305::{
    Key, KeyInit, XChaCha20Poly1305, XNonce,
    aead::{Aead, Generate, Payload},
};
use rusqlite::{Connection, params};
use secrecy::{ExposeSecret, SecretString};
use std::{fs, io::Write as _, os::unix::fs::PermissionsExt};
use tokio::sync::Mutex;
use tracing::Instrument;
use uuid::Uuid;

#[derive(Serialize)]
pub struct Metadata {
    pub id: Uuid,
    pub name: String,
    pub host: String,
    pub enabled: bool,
}

// This type travels only over a private pipe to the host's VM worker.
#[derive(Serialize, Deserialize)]
pub struct Binding {
    pub name: String,
    pub host: String,
    pub secret: String,
}

/// Only credential-shaped variables can become guest environment variables.
/// Bind to one exact hostname. No URLs, wildcards or alternate IP spellings.
pub fn validate(name: &str, host: &str) -> bool {
    let Some((_, last)) = host.rsplit_once('.') else {
        return false;
    };
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_uppercase())
        && name
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
        && ["_TOKEN", "_KEY", "_SECRET", "_PASSWORD"]
            .iter()
            .any(|s| name.ends_with(s))
        && !["LUMI_", "SMOLVM_", "SMOL_", "LD_", "DYLD_"]
            .iter()
            .any(|s| name.starts_with(s))
        && host.len() <= 253
        && !last.bytes().all(|c| c.is_ascii_digit())
        && !last
            .strip_prefix("0x")
            .is_some_and(|s| s.bytes().all(|c| c.is_ascii_hexdigit()))
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
}

fn metadata(site: &Workspace, owner: &str, project: Option<MachineId>) -> Result<Vec<Metadata>> {
    let db = site.connect()?;
    let mut stmt = db.prepare(
        "SELECT c.id, c.name, c.host, g.project IS NOT NULL FROM connections c
         LEFT JOIN connection_grants g ON g.connection=c.id AND g.project=?2
         WHERE c.user_id=?1 ORDER BY c.name",
    )?;
    let mut rows = stmt.query(params![owner, project])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(Metadata {
            id: row.get::<_, String>(0)?.parse()?,
            name: row.get(1)?,
            host: row.get(2)?,
            enabled: row.get(3)?,
        });
    }
    Ok(out)
}

pub fn available(site: &Workspace, owner: &str, project: MachineId) -> Result<Vec<Metadata>> {
    ensure!(site.owns(project, owner)?, "Project unavailable.");
    metadata(site, owner, Some(project))
}

// Create a private key atomically before committing the first secret. Never
// silently replace a lost key while any connection depends on it.
fn cipher(site: &Workspace, db: &Connection) -> Result<XChaCha20Poly1305> {
    let path = site.root().join("connections.key");
    if !path.try_exists()? {
        ensure!(
            !db.query_row("SELECT EXISTS(SELECT 1 FROM connections)", [], |r| r
                .get::<_, bool>(0))?,
            "Missing connection key."
        );
        let mut file = tempfile::NamedTempFile::new_in(site.root())?;
        file.write_all(&Key::try_generate()?)?;
        file.as_file().sync_all()?;
        file.persist_noclobber(&path)?;
        fs::File::open(site.root())?.sync_all()?;
    }
    let info = fs::symlink_metadata(&path)?;
    ensure!(
        info.is_file() && info.permissions().mode() & 0o077 == 0 && info.len() == 32,
        "Invalid or unprotected connection key."
    );
    XChaCha20Poly1305::new_from_slice(&fs::read(path)?)
        .map_err(|_| anyhow::anyhow!("Invalid connection key."))
}

// The destination and identity must stay bound to the encrypted value even
// if someone swaps rows in a database copy or edits a hostname.
fn aad(owner: &str, id: Uuid, name: &str, host: &str) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(
        "lumi.connections.v1",
        owner,
        id,
        name,
        host,
    ))?)
}

pub fn bindings(site: &Workspace, project: MachineId) -> Result<Vec<Binding>> {
    let db = site.connect()?;
    let mut stmt = db.prepare(
        "SELECT c.id, c.user_id, c.name, c.host, c.nonce, c.ciphertext
         FROM connection_grants g JOIN connections c ON c.id=g.connection
         LEFT JOIN project_owners o ON o.project=g.project
         WHERE g.project=?1 AND c.user_id=coalesce(o.user_id,'local') ORDER BY c.name",
    )?;
    let mut rows = stmt.query([project])?;
    let mut out = Vec::new();
    let mut key = None;
    while let Some(row) = rows.next()? {
        let id: Uuid = row.get::<_, String>(0)?.parse()?;
        let owner: String = row.get(1)?;
        let name: String = row.get(2)?;
        let host: String = row.get(3)?;
        let nonce: [u8; 24] = row.get(4)?;
        let ciphertext: Vec<u8> = row.get(5)?;
        ensure!(validate(&name, &host), "Invalid connection.");
        // Open the key once, and only for projects with grants.
        let cipher = match &key {
            Some(cipher) => cipher,
            None => key.insert(cipher(site, &db)?),
        };
        let plain = cipher
            .decrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &ciphertext,
                    aad: &aad(&owner, id, &name, &host)?,
                },
            )
            .ok()
            .context("Could not open connection.")?;
        out.push(Binding {
            name,
            host,
            secret: String::from_utf8(plain)
                .ok()
                .context("Invalid connection.")?,
        });
    }
    Ok(out)
}

type Reply = Result<Json<Value>, ProjectError>;
const MISSING: ProjectError = ProjectError::NotFound("Connection or project unavailable.");
const INVALID: ProjectError = ProjectError::BadRequest("Check the connection details.");

fn failed(error: impl Into<anyhow::Error>) -> ProjectError {
    ProjectError::from(error.into())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Create {
    name: String,
    host: String,
    secret: String,
    project_id: Option<MachineId>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rotate {
    secret: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    enabled: bool,
}

enum Change {
    Create(Create),
    Rotate(Uuid, Rotate),
    Delete(Uuid),
    Grant(Uuid, MachineId, bool),
}

struct Write {
    owner: String,
    info: Metadata,
    project: Option<MachineId>,
    secret: Option<SecretString>,
    create: bool,
}

impl Write {
    fn prepare(
        site: &Workspace,
        owner: String,
        change: Change,
    ) -> Result<(Self, Vec<MachineId>), ProjectError> {
        let project = match &change {
            Change::Create(input) => input.project_id,
            Change::Grant(_, id, _) => Some(*id),
            _ => None,
        };
        if let Some(id) = project
            && !site.owns(id, &owner)?
        {
            return Err(MISSING);
        }
        let list = metadata(site, &owner, project)?;
        let count = list.iter().filter(|c| c.enabled).count();
        let create = matches!(change, Change::Create(_));
        let (info, secret, changed) = match change {
            Change::Create(input) => {
                if !validate(&input.name, &input.host) {
                    return Err(INVALID);
                }
                if list.iter().any(|c| c.name == input.name) {
                    return Err(ProjectError::Conflict(
                        "You already have a connection with that name.",
                    ));
                }
                (
                    Metadata {
                        id: Uuid::new_v4(),
                        name: input.name,
                        host: input.host,
                        enabled: project.is_some(),
                    },
                    Some(input.secret),
                    true,
                )
            }
            Change::Rotate(id, _) | Change::Grant(id, ..) | Change::Delete(id) => {
                let mut info = list.into_iter().find(|c| c.id == id).ok_or(MISSING)?;
                match change {
                    Change::Rotate(_, input) => (info, Some(input.secret), true),
                    Change::Grant(_, _, enabled) => {
                        let changed = info.enabled != enabled;
                        info.enabled = enabled;
                        (info, None, changed)
                    }
                    _ => (info, None, true),
                }
            }
        };
        // Keep the serialized handoff within SmolVM's 1 MiB socket limit.
        if info.enabled && changed && count >= 100 {
            return Err(ProjectError::Conflict(
                "This app already has 100 connections.",
            ));
        }
        if let Some(value) = &secret
            && (value.is_empty()
                || !value.bytes().all(|c| c.is_ascii_graphic())
                || value.len() + value.matches(['"', '\\']).count() > 8192)
        {
            return Err(ProjectError::BadRequest(
                "Enter the key alone without spaces, up to 8 KiB.",
            ));
        }
        let affected = if !changed || (create && project.is_none()) {
            Vec::new()
        } else if let Some(id) = project {
            vec![id]
        } else {
            let db = site.connect()?;
            let mut stmt = db
                .prepare(
                    "SELECT project FROM connection_grants WHERE connection=?1 ORDER BY project",
                )
                .map_err(failed)?;
            let mut ids = Vec::new();
            let mut rows = stmt.query([info.id.to_string()]).map_err(failed)?;
            while let Some(row) = rows.next().map_err(failed)? {
                ids.push(row.get(0).map_err(failed)?);
            }
            ids
        };
        Ok((
            Self {
                owner,
                info,
                project,
                secret: secret.map(SecretString::from),
                create,
            },
            affected,
        ))
    }

    fn save(self, site: &Workspace) -> Result<Value> {
        let Self {
            owner,
            info,
            project,
            secret,
            create,
        } = self;
        let mut db = site.connect()?;
        let tx = db.transaction()?;
        let id = info.id.to_string();
        if let Some(value) = secret {
            let key = cipher(site, &tx)?;
            let nonce = XNonce::try_generate()?;
            let ciphertext = key
                .encrypt(
                    &nonce,
                    Payload {
                        msg: value.expose_secret().as_bytes(),
                        aad: &aad(&owner, info.id, &info.name, &info.host)?,
                    },
                )
                .ok()
                .context("Could not save connection.")?;
            if create {
                tx.execute("INSERT INTO connections(id,user_id,name,host,nonce,ciphertext) VALUES (?1,?2,?3,?4,?5,?6)",
                    params![id, owner, info.name, info.host, &nonce[..], ciphertext])?;
            } else {
                tx.execute(
                    "UPDATE connections SET nonce=?3, ciphertext=?4 WHERE id=?1 AND user_id=?2",
                    params![id, owner, &nonce[..], ciphertext],
                )?;
            }
        } else if project.is_none() {
            tx.execute(
                "DELETE FROM connections WHERE id=?1 AND user_id=?2",
                params![id, owner],
            )?;
            tx.commit()?;
            return Ok(json!({}));
        }
        if let Some(project) = project {
            tx.execute(if info.enabled {
                "INSERT INTO connection_grants(project,connection) VALUES (?1,?2) ON CONFLICT DO NOTHING"
            } else {
                "DELETE FROM connection_grants WHERE project=?1 AND connection=?2"
            }, params![project, id])?;
        }
        tx.commit()?;
        Ok(json!(info))
    }
}

// Serialize grant changes with rotations and deletions so a VM cannot start
// with stale credentials between finding affected projects and committing.
// Finish the transition even if the browser disconnects during a VM stop.
async fn modify(site: Workspace, pool: Pool, user: User, change: Change) -> Reply {
    static WRITES: Mutex<()> = Mutex::const_new(());
    tokio::spawn(
        async move {
            let _write = WRITES.lock().await;
            let db = site.clone();
            let (op, affected) =
                tokio::task::spawn_blocking(move || Write::prepare(&db, user.id, change))
                    .await
                    .map_err(failed)??;
            let _projects = pool.disconnect(&affected).await?;
            tokio::task::spawn_blocking(move || op.save(&site))
                .await
                .map_err(failed)?
                .map(Json)
                .map_err(failed)
        }
        .in_current_span(),
    )
    .await
    .map_err(failed)?
}

async fn list(State(site): State<Workspace>, Extension(user): Extension<User>) -> Reply {
    tokio::task::spawn_blocking(move || metadata(&site, &user.id, None))
        .await
        .map_err(failed)?
        .map(|list| Json(json!(list)))
        .map_err(failed)
}

async fn project_list(
    State(site): State<Workspace>,
    Extension(user): Extension<User>,
    Path(project): Path<MachineId>,
) -> Reply {
    tokio::task::spawn_blocking(move || {
        if !site.owns(project, &user.id)? {
            return Err(MISSING);
        }
        Ok(Json(json!(metadata(&site, &user.id, Some(project))?)))
    })
    .await
    .map_err(failed)?
}

// Suppress JSON deserialization details. They may include a submitted token.
async fn create(
    State(site): State<Workspace>,
    Extension(pool): Extension<Pool>,
    Extension(user): Extension<User>,
    input: Result<Json<Create>, JsonRejection>,
) -> Reply {
    modify(
        site,
        pool,
        user,
        Change::Create(input.map_err(|_| INVALID)?.0),
    )
    .await
}
async fn rotate(
    State(site): State<Workspace>,
    Extension(pool): Extension<Pool>,
    Extension(user): Extension<User>,
    Path(id): Path<Uuid>,
    input: Result<Json<Rotate>, JsonRejection>,
) -> Reply {
    modify(
        site,
        pool,
        user,
        Change::Rotate(id, input.map_err(|_| INVALID)?.0),
    )
    .await
}
async fn delete(
    State(site): State<Workspace>,
    Extension(pool): Extension<Pool>,
    Extension(user): Extension<User>,
    Path(id): Path<Uuid>,
) -> Reply {
    modify(site, pool, user, Change::Delete(id)).await
}
async fn grant(
    State(site): State<Workspace>,
    Extension(pool): Extension<Pool>,
    Extension(user): Extension<User>,
    Path((project, id)): Path<(MachineId, Uuid)>,
    input: Result<Json<Grant>, JsonRejection>,
) -> Reply {
    modify(
        site,
        pool,
        user,
        Change::Grant(id, project, input.map_err(|_| INVALID)?.enabled),
    )
    .await
}

pub fn router() -> Router<Workspace> {
    Router::new()
        .route("/api/connections", get(list).post(create))
        .route(
            "/api/connections/{connection_id}",
            put(rotate).delete(delete),
        )
        .route("/api/projects/{id}/connections", get(project_list))
        .route("/api/projects/{id}/connections/{connection_id}", put(grant))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{self, Auth};
    use crate::store::{Brief, Starter};
    use axum::{
        body::{Body, to_bytes},
        extract::Request,
        middleware,
    };
    use tower::ServiceExt;

    const TOKEN: &str = "synthetic-credential-0001";

    fn project(site: &Workspace, owner: &str) -> Result<MachineId> {
        Ok(site
            .create_for(
                Brief {
                    title: "App".into(),
                    description: String::new(),
                    starter: Starter::Blank,
                },
                owner,
            )?
            .id)
    }

    fn create_for(site: &Workspace, owner: &str, project: MachineId) -> Result<Uuid> {
        let input = Create {
            name: "SAMPLE_KEY".into(),
            host: "api.example.org".into(),
            secret: TOKEN.into(),
            project_id: Some(project),
        };
        let (write, affected) = Write::prepare(site, owner.into(), Change::Create(input)).unwrap();
        assert_eq!(affected, [project]);
        let id = write.info.id;
        write.save(site)?;
        Ok(id)
    }

    #[test]
    fn only_one_exact_host_and_credential_names() {
        for name in [
            "TOKEN",
            "PATH",
            "BASH_ENV",
            "LD_PRELOAD",
            "LUMI_KEY",
            "SMOLVM_TOKEN",
            "OTHER=API_KEY",
            "token",
            "A B_KEY",
        ] {
            assert!(!validate(name, "api.example.org"));
        }
        for host in [
            "*.example.org",
            "example.org:443",
            "https://example.org",
            "example.org/x",
            "api.Example.org",
            "127.0.0.1",
            "127.0x1",
            "a..org",
            "-a.org",
            "api.example.org.",
        ] {
            assert!(!validate("SAMPLE_TOKEN", host));
        }
        assert!(validate("SERVICE_2_API_KEY", "api-v2.example.org"));
    }

    #[test]
    fn encryption_survives_restart_and_binds_destination_and_owner() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let app = project(&site, "first")?;
        let other = project(&site, "second")?;
        let id = create_for(&site, "first", app)?;
        let site = Workspace::open(dir.path())?;
        let key = site.root().join("connections.key");
        assert_eq!(fs::metadata(&key)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(bindings(&site, app)?[0].secret, TOKEN);
        assert!(
            !fs::read(site.root().join("lumi.sqlite3"))?
                .windows(TOKEN.len())
                .any(|b| b == TOKEN.as_bytes())
        );
        assert!(available(&site, "second", app).is_err());
        assert!(available(&site, "second", other)?.is_empty());
        assert!(!serde_json::to_string(&available(&site, "first", app)?)?.contains(TOKEN));

        // Even an inconsistent grant cannot hand a credential to another owner.
        let db = site.connect()?;
        db.execute(
            "INSERT INTO connection_grants VALUES (?1,?2)",
            params![other.to_string(), id.to_string()],
        )?;
        assert!(bindings(&site, other)?.is_empty());
        db.execute("UPDATE connections SET user_id='second'", [])?;
        assert!(bindings(&site, other).is_err());
        db.execute(
            "UPDATE connections SET user_id='first', host='unexpected.example.org'",
            [],
        )?;
        assert!(bindings(&site, app).is_err());
        db.execute("UPDATE connections SET host='api.example.org'", [])?;
        fs::rename(&key, site.root().join("saved-key"))?;
        assert!(bindings(&site, app).is_err());
        assert!(!key.exists());
        Ok(())
    }

    async fn request(
        router: &Router,
        method: &str,
        path: &str,
        body: Value,
        status: u16,
    ) -> Result<Value> {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))?;
        let res = router.clone().oneshot(req).await?;
        assert_eq!(res.status().as_u16(), status);
        let bytes = to_bytes(res.into_body(), 8192).await?;
        assert!(!String::from_utf8_lossy(&bytes).contains("synthetic-credential"));
        if status == 200 {
            Ok(serde_json::from_slice(&bytes)?)
        } else {
            Ok(Value::Null)
        }
    }

    #[tokio::test]
    async fn grants_rotation_revocation_and_errors_are_owner_scoped() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let (a, b, foreign) = (
            project(&site, "local")?,
            project(&site, "local")?,
            project(&site, "other")?,
        );
        let someone = create_for(&site, "other", foreign)?;
        let api = router()
            .route_layer(middleware::from_fn(auth::require))
            .layer(Extension(Auth::default()))
            .layer(Extension(Pool::new(site.clone(), Default::default())))
            .with_state(site.clone());
        let path = "/api/connections";
        let mut data = json!({"name":"SAMPLE_KEY","host":"api.example.org","secret":TOKEN});
        request(&api, "POST", path, json!({"unexpected":TOKEN}), 400).await?;
        request(
            &api,
            "POST",
            path,
            json!({"name":"TEST_TOKEN","host":"api.example.org","secret":"inject\nheader"}),
            400,
        )
        .await?;
        data["projectId"] = json!(foreign);
        request(&api, "POST", path, data.clone(), 404).await?;
        data["projectId"] = json!(a);
        let created = request(&api, "POST", path, data.clone(), 200).await?;
        request(&api, "POST", path, data, 409).await?;
        let id = created["id"].as_str().unwrap();
        let item = format!("{path}/{id}");
        let grant = format!("/api/projects/{b}/connections/{id}");
        let enabled = json!({"enabled":true});
        assert_eq!(created["enabled"], true);
        assert_eq!(bindings(&site, a)?[0].secret, TOKEN);
        assert!(bindings(&site, b)?.is_empty());
        assert_eq!(
            request(&api, "GET", path, Value::Null, 200)
                .await?
                .as_array()
                .unwrap()
                .len(),
            1
        );
        request(
            &api,
            "GET",
            &format!("/api/projects/{foreign}/connections"),
            Value::Null,
            404,
        )
        .await?;
        request(
            &api,
            "PUT",
            &format!("/api/projects/{foreign}/connections/{id}"),
            enabled.clone(),
            404,
        )
        .await?;
        request(
            &api,
            "PUT",
            &format!("/api/projects/{b}/connections/{someone}"),
            enabled.clone(),
            404,
        )
        .await?;
        request(
            &api,
            "DELETE",
            &format!("{path}/{someone}"),
            Value::Null,
            404,
        )
        .await?;
        request(&api, "PUT", &grant, enabled, 200).await?;
        let rotated = json!({"secret":"synthetic-credential-0002"});
        request(
            &api,
            "PUT",
            &format!("{path}/{someone}"),
            rotated.clone(),
            404,
        )
        .await?;
        request(&api, "PUT", &item, rotated, 200).await?;
        assert_eq!(bindings(&site, a)?[0].secret, "synthetic-credential-0002");
        assert_eq!(bindings(&site, b)?[0].secret, "synthetic-credential-0002");
        request(&api, "PUT", &grant, json!({"enabled":false}), 200).await?;
        assert!(bindings(&site, b)?.is_empty());
        request(&api, "DELETE", &item, Value::Null, 200).await?;
        assert!(bindings(&site, a)?.is_empty());
        assert_eq!(bindings(&site, foreign)?[0].secret, TOKEN);
        Ok(())
    }
}
