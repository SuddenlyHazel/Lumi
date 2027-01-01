use crate::MachineId;
use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection, OptionalExtension, ToSql, params,
    types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef},
};
use rusqlite_from_row::FromRow;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Starter {
    Blank,
    Energy,
    Spending,
    Focus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Brief {
    pub title: String,
    pub description: String,
    pub starter: Starter,
}

impl Brief {
    pub fn validate(&mut self) -> Result<()> {
        self.title = self.title.trim().to_owned();
        self.description = self.description.trim().to_owned();
        ensure!(
            (1..=100).contains(&self.title.chars().count()),
            "Use a title of 1 to 100 characters."
        );
        ensure!(
            self.description.chars().count() <= 4000,
            "Keep the brief under 4,001 characters."
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Project {
    pub id: MachineId,
    pub revision: i64,
    #[serde(flatten)]
    #[from_row(rename = "body")]
    pub brief: Brief,
}

// Keep structured records in their existing JSON text columns. Read from
// SQLite's borrowed text directly, without an intermediate String or Value.
macro_rules! json_column {
    ($ty:ty) => {
        impl FromSql for $ty {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                serde_json::from_str(value.as_str()?).map_err(FromSqlError::other)
            }
        }

        impl ToSql for $ty {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                serde_json::to_string(self)
                    .map(ToSqlOutput::from)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))
            }
        }
    };
}

json_column!(Brief);
json_column!(App);
json_column!(crate::services::Config);

#[derive(Clone)]
pub struct Workspace(PathBuf);

impl Workspace {
    pub fn open(dir: &Path) -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .context("Create the Lumi data directory")?;
        let site = Self(dir.canonicalize()?.join("lumi.sqlite3"));
        let db = site.connect()?;
        // Only open workspaces whose accepted versions carry service metadata.
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            version == 2 || (version == 0 && !db.table_exists(None, "drafts")?),
            "Incompatible workspace format. Use a new --data-dir or reopen this workspace with its matching Lumi executable."
        );
        db.execute_batch(include_str!("schema.sql"))?;
        Ok(site)
    }

    pub fn root(&self) -> &Path {
        self.0.parent().expect("workspace database has a parent")
    }

    pub(crate) fn connect(&self) -> Result<Connection> {
        let db = Connection::open(&self.0)?;
        db.pragma_update(None, "foreign_keys", true)?;
        Ok(db)
    }

    #[cfg(any(feature = "microvm", test))]
    pub fn list(&self) -> Result<Vec<Project>> {
        self.list_for(None)
    }

    // Only the internal VM manager needs to enumerate every owner's projects.
    pub fn list_for(&self, user: Option<&str>) -> Result<Vec<Project>> {
        let db = self.connect()?;
        let mut query = db.prepare(
            "SELECT d.id, d.revision, d.body FROM drafts d LEFT JOIN project_owners o ON o.project=d.id
             WHERE ?1 IS NULL OR coalesce(o.user_id,'local')=?1 ORDER BY d.updated DESC, d.rowid DESC")?;
        let rows = query.query_map([user], Project::try_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn read(&self, id: MachineId) -> Result<Option<Project>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT id, revision, body FROM drafts WHERE id=?1",
                [id],
                Project::try_from_row,
            )
            .optional()?)
    }

    pub fn owns(&self, id: MachineId, user: &str) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM drafts d LEFT JOIN project_owners o ON d.id=o.project
             WHERE d.id=?1 AND coalesce(o.user_id,'local')=?2)",
            params![id, user],
            |row| row.get(0),
        )?)
    }

    #[cfg(test)]
    pub fn create(&self, brief: Brief) -> Result<Project> {
        self.create_for(brief, "local")
    }

    pub fn create_for(&self, mut brief: Brief, user: &str) -> Result<Project> {
        brief.validate()?;
        let mut db = self.connect()?;
        let tx = db.transaction()?;
        let id = self.new_machine_id()?;
        // Both a failed insert and a failed commit leave an allocated key.
        // Drop the transaction before checking registration on a new connection.
        let result = Self::insert_project(&tx, id, brief, user).and_then(|project| {
            tx.commit()?;
            Ok(project)
        });
        if result.is_err() && self.discard_unregistered_key(id).is_err() {
            tracing::warn!(%id, "Could not clean up an unused project key");
        }
        result
    }

    fn insert_project(
        tx: &rusqlite::Transaction<'_>,
        id: MachineId,
        brief: Brief,
        user: &str,
    ) -> Result<Project> {
        tx.execute(
            "INSERT INTO drafts(id,body) VALUES (?1,?2)",
            params![id, brief],
        )?;
        if user != "local" {
            tx.execute(
                "INSERT INTO project_owners(project,user_id) VALUES (?1,?2)",
                params![id, user],
            )?;
        }
        Ok(Project {
            id,
            revision: 1,
            brief,
        })
    }

    // A stale tab or an old agent session cannot overwrite a more recent save.
    pub fn update(&self, mut project: Project) -> Result<Option<Project>> {
        project.brief.validate()?;
        let changed = self.connect()?.execute(
            "UPDATE drafts SET revision = revision + 1, body = ?1, updated = unixepoch('subsec')
             WHERE id = ?2 AND revision = ?3",
            params![project.brief, project.id, project.revision,],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        project.revision += 1;
        Ok(Some(project))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ConnectionRequest {
    pub name: String,
    pub host: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connection_requests: Vec<ConnectionRequest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub port_requests: Vec<crate::ports::PortRequest>,
}

/// The guest uses Git SHA-1 repositories and returns full, lowercase object IDs.
#[cfg(any(test, feature = "microvm"))]
pub(crate) fn valid_commit(id: &str) -> bool {
    id.len() == 40
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PiSession {
    pub id: String,
    pub leaf: String,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct App {
    /// The guest found a preview entry point in the accepted commit.
    pub ready: bool,
    pub history: Vec<Message>,
    // Saved in the same transaction as the Git version and visible transcript.
    // The full Pi session, including tool results, stays on the project disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi: Option<PiSession>,
    // Version zero denotes a draft with no saved source changes yet.
    #[serde(skip)]
    pub version: i64,
    #[serde(skip)]
    pub commit: Option<String>,
}

impl App {
    pub fn summary(&self) -> serde_json::Value {
        serde_json::json!({
            "history": self.history,
            "ready": self.ready,
            "version": self.version,
            "commit": self.commit,
        })
    }
}

#[cfg(any(test, feature = "microvm"))]
#[derive(Debug, Default)]
pub struct TurnEvidence {
    pub summary: String,
    pub base_commit: Option<String>,
    pub activity: Vec<String>,
    /// Validated service declarations from the new commit's lumi.json.
    pub services: crate::services::Config,
    pub port_requests: Vec<crate::ports::PortRequest>,
}

#[derive(Debug, Serialize, FromRow)]
pub struct Version {
    pub version: i64,
    #[from_row(rename = "commit_id")]
    pub commit: String,
    pub created: f64,
    pub summary: String,
}

#[path = "history.rs"]
mod history;

#[path = "deployments.rs"]
pub(crate) mod deployments;

#[cfg(any(feature = "microvm", test))]
#[path = "publications.rs"]
pub mod publications;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn app_and_chat_commit_together_only_for_the_selected_revision() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        let first = db.create(Brief {
            title: "Todo".into(),
            description: "".into(),
            starter: Starter::Blank,
        })?;
        let other = db.create(first.brief.clone())?;
        let mut app = App {
            ready: true,
            commit: Some("a".repeat(40)),
            history: vec![Message {
                role: "user".into(),
                content: "Create a page".into(),
                connection_requests: vec![],
                port_requests: vec![],
            }],
            ..Default::default()
        };
        assert_eq!(
            db.save_turn(first.clone(), &mut app, TurnEvidence::default())?
                .unwrap()
                .revision,
            2
        );
        assert_eq!(app.version, 1);
        assert!(db.finish_turn(first.clone(), &App::default())?.is_none());
        assert_eq!(db.app(other.id)?, App::default());
        assert_eq!(Workspace::open(dir.path())?.app(first.id)?, app);
        Ok(())
    }

    #[test]
    fn reopen_edit_and_reject_stale_saves() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let mut brief = Brief {
            title: " ".into(),
            description: String::new(),
            starter: Starter::Focus,
        };
        assert!(site.create(brief.clone()).is_err());
        brief.title = " Focus ".into();
        let first = site.create(brief)?;
        let reopened = Workspace::open(dir.path())?;
        let mut draft = reopened.list()?.remove(0);
        assert_eq!(draft.brief.title, "Focus");
        draft.brief.title = "Focus hours".into();
        assert_eq!(reopened.update(draft)?.unwrap().revision, 2);
        assert!(site.update(first.clone())?.is_none());
        assert_eq!(site.read(first.id)?.unwrap().brief.title, "Focus hours");
        Ok(())
    }
}
