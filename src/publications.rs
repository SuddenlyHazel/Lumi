//! A publication keeps its address and the ID of the commit accepted on its
//! own VM. A single draft version can produce a different release commit.
use super::*;
use serde_json::{Value, json};

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Publication {
    pub id: MachineId,
    pub title: String,
    pub version: i64,
    pub published_at: f64,
    pub active: bool,
    /// Only the host uses this ID to open the serving VM's Git repository.
    #[serde(skip_serializing)]
    pub(crate) release_commit: String,
}

fn publication(row: &rusqlite::Row<'_>) -> rusqlite::Result<Publication> {
    let id = row.get(0)?;
    Ok(Publication {
        id,
        title: row.get(1)?,
        version: row.get(2)?,
        published_at: row.get(3)?,
        active: row.get(4)?,
        release_commit: row.get(5)?,
    })
}

impl Workspace {
    /// The owner can reopen an offline publication at its original address.
    pub fn publication(&self, project: MachineId) -> Result<Option<Publication>> {
        Ok(self.connect()?.query_row(
            "SELECT id, title, version, published_at, active, release_commit FROM publications WHERE project=?1",
            [project],
            publication,
        ).optional()?)
    }

    pub fn published(&self) -> Result<Vec<Publication>> {
        let db = self.connect()?;
        let mut query = db.prepare(
            "SELECT id, title, version, published_at, active, release_commit FROM publications WHERE active=1",
        )?;
        let rows = query.query_map([], publication)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Keep draft IDs, owners, private briefs, and release commit IDs out of the catalog.
    pub fn catalog(&self, user: &str) -> Result<Vec<Value>> {
        let db = self.connect()?;
        let mut query = db.prepare(
            "SELECT p.id, p.title, p.version, p.published_at, o.user_id=?1
             FROM publications p JOIN project_owners o ON o.project=p.project
             WHERE p.active=1 ORDER BY p.published_at DESC, p.id",
        )?;
        let rows = query.query_map([user], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "title": row.get::<_, String>(1)?,
                "version": row.get::<_, i64>(2)?,
                "publishedAt": row.get::<_, f64>(3)?,
                "mine": row.get::<_, bool>(4)?,
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn is_published(&self, id: MachineId) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM publications WHERE id=?1 AND active=1)",
            [id],
            |row| row.get(0),
        )?)
    }

    /// Only an active publication may wake its VM.
    pub fn release(&self, id: MachineId) -> Result<Option<(String, bool)>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT release_commit, network FROM publications WHERE id=?1 AND active=1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    // The VM may take a while to prepare. Check ownership, revision and source
    // version in the same statement that makes this release discoverable.
    #[expect(clippy::too_many_arguments)]
    pub fn save_publication(
        &self,
        project: MachineId,
        revision: i64,
        owner: &str,
        id: MachineId,
        version: i64,
        release_commit: &str,
        network: bool,
    ) -> Result<Publication> {
        ensure!(valid_commit(release_commit), "Invalid release commit.");
        let mut db = self.connect()?;
        let tx = db.transaction()?;
        let saved = tx
            .query_row(
                "INSERT INTO publications(id, project, title, version, release_commit, network)
             SELECT ?4, d.id, d.body ->> '$.title', ?5, ?6, ?7
             FROM drafts d JOIN project_owners o ON o.project=d.id
             WHERE d.id=?1 AND d.revision=?2 AND o.user_id=?3
               AND (SELECT MAX(version) FROM app_versions WHERE project=d.id)=?5
               AND NOT EXISTS (SELECT 1 FROM drafts WHERE id=?4)
             ON CONFLICT(project) DO UPDATE SET
               title=excluded.title, version=excluded.version, release_commit=excluded.release_commit,
               network=excluded.network, published_at=excluded.published_at, active=1
             WHERE publications.id=excluded.id
             RETURNING id, title, version, published_at, active, release_commit",
                params![
                    project,
                    revision,
                    owner,
                    id,
                    version,
                    release_commit,
                    network
                ],
                publication,
            )
            .optional()?
            .context(crate::project_error::ProjectError::Conflict(
                "Could not publish this version. Reopen the project and try again.",
            ))?;
        tx.commit()?;
        Ok(saved)
    }

    pub fn unpublish(&self, project: MachineId, revision: i64, owner: &str) -> Result<Publication> {
        let mut db = self.connect()?;
        let tx = db.transaction()?;
        let saved = tx
            .query_row(
                "UPDATE publications SET active=0
             WHERE project=?1 AND EXISTS (
               SELECT 1 FROM drafts d JOIN project_owners o ON o.project=d.id
               WHERE d.id=?1 AND d.revision=?2 AND o.user_id=?3
             ) RETURNING id, title, version, published_at, active, release_commit",
                params![project, revision, owner],
                publication,
            )
            .optional()?
            .context(crate::project_error::ProjectError::Conflict(
                "Could not unpublish this app. Reopen the project and try again.",
            ))?;
        tx.commit()?;
        Ok(saved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "1111111111111111111111111111111111111111";
    const SECOND: &str = "2222222222222222222222222222222222222222";

    fn brief() -> Brief {
        Brief {
            title: "Reading list".into(),
            description: "Private instructions".into(),
            starter: Starter::Blank,
        }
    }

    fn edit(site: &Workspace, project: Project) -> Result<Project> {
        let app = App {
            ready: true,
            commit: Some(format!("{:040x}", project.revision)),
            ..Default::default()
        };
        site.finish_turn(project, &app)?.context("Missing draft")
    }

    #[test]
    fn publication_stays_separate_until_the_owner_publishes_again() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        let mut draft = edit(&db, db.create_for(brief(), "alice")?)?;
        let project = draft.id;
        let id = MachineId::ephemeral();
        assert!(db.publication(project)?.is_none());
        let saved = db.save_publication(project, draft.revision, "alice", id, 1, FIRST, false)?;
        assert!(db.is_published(id)?);
        assert_ne!(
            db.app(project)?.commit.as_deref(),
            Some(saved.release_commit.as_str())
        );
        assert!(serde_json::to_value(&saved)?.get("releaseCommit").is_none());
        assert!(!db.is_published(project)?);
        assert!(db.read(id)?.is_none());
        assert!(!db.owns(id, "alice")?);
        assert_eq!(db.list_for(Some("alice"))?.len(), 1);
        assert!(db.list_for(Some("bob"))?.is_empty());
        assert_eq!(db.read(project)?.unwrap().revision, draft.revision);
        assert_eq!(db.catalog("alice")?[0]["mine"], true);
        assert_eq!(
            db.catalog("bob")?,
            [json!({
                "id":id, "title":"Reading list", "version":1,
                "publishedAt":saved.published_at, "mine":false,
            })]
        );

        draft.brief.title = "Book club".into();
        let draft = edit(&db, db.update(draft)?.unwrap())?;
        let db = Workspace::open(dir.path())?;
        assert_eq!(db.published()?, [saved]);
        assert_eq!(db.release(id)?, Some((FIRST.into(), false)));
        let update = db.save_publication(project, draft.revision, "alice", id, 2, SECOND, true)?;
        assert_eq!(update.title, "Book club");
        assert_eq!(update.id, id);
        assert_eq!(update.version, 2);
        assert_eq!(db.release(id)?, Some((SECOND.into(), true)));

        let offline = db.unpublish(project, draft.revision, "alice")?;
        assert!(!offline.active);
        assert_eq!(offline.release_commit, SECOND);
        assert_eq!(db.publication(project)?, Some(offline));
        assert!(!db.is_published(id)?);
        assert!(db.release(id)?.is_none());
        assert!(db.published()?.is_empty());
        assert!(db.catalog("bob")?.is_empty());
        let again = db.save_publication(project, draft.revision, "alice", id, 2, SECOND, true)?;
        assert!(again.active);
        assert_eq!(again.id, id);
        Ok(())
    }

    #[test]
    fn publication_rejects_stale_or_unauthorized_changes_and_conflicting_ids() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        let draft = edit(&db, db.create_for(brief(), "alice")?)?;
        let local = edit(&db, db.create(brief())?)?;
        let project = draft.id;
        let rev = draft.revision;
        let id = MachineId::ephemeral();
        let save = |revision, owner: &str, dest, version| {
            db.save_publication(project, revision, owner, dest, version, SECOND, false)
        };
        assert!(
            db.save_publication(local.id, local.revision, "local", id, 1, FIRST, true)
                .is_err()
        );
        assert!(save(rev, "alice", local.id, 1).is_err());
        assert!(
            db.save_publication(project, rev, "alice", id, 1, "invalid", false)
                .is_err()
        );
        let saved = db.save_publication(project, rev, "alice", id, 1, FIRST, true)?;
        let current = edit(&db, draft)?.revision;
        assert!(save(current, "alice", id, 1).is_err());
        assert!(save(rev, "alice", id, 2).is_err());
        assert!(save(current, "bob", id, 2).is_err());
        assert!(save(current, "alice", MachineId::ephemeral(), 2).is_err());
        assert!(db.unpublish(project, rev, "alice").is_err());
        assert!(db.unpublish(project, current, "bob").is_err());
        assert_eq!(db.publication(project)?, Some(saved));
        assert_eq!(db.release(id)?, Some((FIRST.into(), true)));
        db.unpublish(project, current, "alice")?;
        let commit = db.app(project)?.commit.unwrap();
        assert!(
            db.save_fork(project, current, "alice", id, &commit)
                .is_err()
        );
        assert!(db.read(id)?.is_none());
        Ok(())
    }
}
