//! A publication keeps its address and the ID of the commit accepted on its
//! own VM. A single draft version can produce a different release commit.
use super::*;
use serde_json::{Value, json};

#[derive(Debug, Serialize, PartialEq, FromRow)]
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

#[cfg(feature = "microvm")]
impl Publication {
    // The draft revision does not change on publish or rollback. Give the
    // owner's confirmation a separate guard against a stale browser tab.
    pub(crate) fn tag(&self) -> String {
        format!("{}-{:x}", self.id, self.published_at.to_bits())
    }

    pub(crate) fn studio(&self) -> Value {
        let mut value = json!(self);
        value["release"] = json!(self.tag());
        value
    }
}

impl Workspace {
    /// The owner can reopen an offline publication at its original address.
    pub fn publication(&self, project: MachineId) -> Result<Option<Publication>> {
        Ok(self.connect()?.query_row(
            "SELECT id, title, version, published_at, active, release_commit FROM publications WHERE project=?1",
            [project],
            Publication::try_from_row,
        ).optional()?)
    }

    pub fn published(&self) -> Result<Vec<Publication>> {
        let db = self.connect()?;
        let mut query = db.prepare(
            "SELECT id, title, version, published_at, active, release_commit FROM publications WHERE active=1",
        )?;
        let rows = query.query_map([], Publication::try_from_row)?;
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

    /// Two releases can point at identical bytes but have different drafts,
    /// service declarations or network settings. Identify each by its attempt.
    pub(crate) fn releases(&self, project: MachineId) -> Result<Vec<Value>> {
        let db = self.connect()?;
        let mut query = db.prepare(
            "SELECT r.id,r.version,v.commit_id,r.release_commit,r.published_at,r.network,
                    r.rowid=(SELECT max(rowid) FROM releases WHERE project=?1)
             FROM releases r JOIN app_versions v ON v.project=r.project AND v.version=r.version
             WHERE r.project=?1 ORDER BY r.rowid DESC",
        )?;
        let rows = query.query_map([project], |row| {
            Ok(json!({
                "id":row.get::<_,String>(0)?,
                "version":row.get::<_,i64>(1)?,
                "sourceCommit":row.get::<_,String>(2)?,
                "releaseCommit":row.get::<_,String>(3)?,
                "publishedAt":row.get::<_,f64>(4)?,
                "network":row.get::<_,bool>(5)?,
                "current":row.get::<_,bool>(6)?,
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Only the active publication may reopen an older commit from its disk.
    pub(crate) fn rollback_release(
        &self,
        project: MachineId,
        id: &str,
    ) -> Result<(i64, String, String, bool)> {
        self.connect()?
            .query_row(
                "SELECT r.version,v.commit_id,r.release_commit,r.network
             FROM releases r JOIN publications p ON p.project=r.project
             JOIN app_versions v ON v.project=r.project AND v.version=r.version
             WHERE p.active AND r.project=?1 AND r.id=?2
               AND r.rowid < (SELECT max(rowid) FROM releases WHERE project=?1)",
                params![project, id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
            .context(crate::project_error::ProjectError::Conflict(
                "Choose an earlier release of a published app.",
            ))
    }

    pub(crate) fn version_services(
        &self,
        project: MachineId,
        version: i64,
    ) -> Result<crate::services::Config> {
        Ok(self.connect()?.query_row(
            "SELECT services FROM app_versions WHERE project=?1 AND version=?2",
            params![project, version],
            |row| row.get(0),
        )?)
    }

    #[cfg(test)]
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
        let source = self
            .version_commit(project, version)?
            .context("Unknown version")?;
        let attempt = self.start_deployment(project, revision, version, &source, "publish")?;
        let result = self.stage_target(project, &attempt, id).and_then(|()| {
            self.save_deployed_publication(
                project,
                revision,
                owner,
                id,
                version,
                release_commit,
                network,
                &attempt,
            )
        });
        if result.is_err() {
            self.finish_deployment(project, &attempt, "failed", "unchanged", None)?;
        }
        result
    }

    /// Check the revision and selected release again after the VM starts.
    /// The catalog, pinned version, release history and successful attempt
    /// must become visible together even if the host crashes during a save.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn save_deployed_publication(
        &self,
        project: MachineId,
        revision: i64,
        owner: &str,
        id: MachineId,
        version: i64,
        release_commit: &str,
        network: bool,
        attempt: &str,
    ) -> Result<Publication> {
        ensure!(valid_commit(release_commit), "Invalid release commit.");
        let mut db = self.connect()?;
        let tx = db.transaction()?;
        let saved = tx
            .query_row(
                "INSERT INTO publications(id, project, title, version, release_commit, network)
             SELECT ?4, d.id, CASE WHEN a.kind='rollback' THEN p.title ELSE d.body ->> '$.title' END,
                    ?5, ?6, ?7
             FROM drafts d JOIN project_owners o ON o.project=d.id
             JOIN deployments a ON a.project=d.id AND a.revision=d.revision AND a.version=?5
             LEFT JOIN publications p ON p.project=d.id
             WHERE d.id=?1 AND d.revision=?2 AND o.user_id=?3
               AND a.id=?8 AND a.target=?4 AND a.status='running'
               AND ((a.kind='publish' AND (SELECT max(version) FROM app_versions WHERE project=d.id)=?5)
                 OR (a.kind='rollback' AND p.active AND EXISTS (
                     SELECT 1 FROM releases WHERE project=d.id AND version=?5
                       AND release_commit=?6 AND network=?7
                       AND rowid < (SELECT max(rowid) FROM releases WHERE project=d.id))))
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
                    network,
                    attempt
                ],
                Publication::try_from_row,
            )
            .optional()?
            .context(crate::project_error::ProjectError::Conflict(
                "Could not publish this version. Reopen the project and try again.",
            ))?;
        tx.execute(
            "INSERT INTO releases(id,project,version,release_commit,network,published_at)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                attempt,
                project,
                version,
                release_commit,
                network,
                saved.published_at
            ],
        )?;
        Self::complete_attempt(
            &tx,
            project,
            attempt,
            "succeeded",
            "live",
            None,
            Some(release_commit),
        )?;
        tx.commit()?;
        Ok(saved)
    }

    pub fn unpublish(&self, project: MachineId, revision: i64, owner: &str) -> Result<Publication> {
        let mut db = self.connect()?;
        let tx = db.transaction()?;
        let saved = tx
            .query_row(
                "UPDATE publications SET active=0
             WHERE project=?1
               AND NOT EXISTS (SELECT 1 FROM deployments WHERE project=?1 AND status='running')
               AND EXISTS (
               SELECT 1 FROM drafts d JOIN project_owners o ON o.project=d.id
               WHERE d.id=?1 AND d.revision=?2 AND o.user_id=?3
             ) RETURNING id, title, version, published_at, active, release_commit",
                params![project, revision, owner],
                Publication::try_from_row,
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

    #[test]
    fn rollback_pins_saved_services_and_network_even_when_release_commits_match() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        let draft = edit(&db, db.create_for(brief(), "alice")?)?;
        let project = draft.id;
        let vm = MachineId::ephemeral();
        db.save_publication(project, draft.revision, "alice", vm, 1, FIRST, false)?;
        let mut app = App {
            ready: true,
            commit: Some(SECOND.into()),
            ..App::default()
        };
        let evidence = TurnEvidence {
            services: crate::services::Config::parse(json!({
                "exports":{"forecast":{"port":9000,"protocol":"tcp"}}
            }))?,
            ..Default::default()
        };
        let mut newer = db.save_turn(draft, &mut app, evidence)?.unwrap();
        let serving = db.save_publication(project, newer.revision, "alice", vm, 2, FIRST, true)?;
        newer.brief.title = "Private rename".into();
        let rev = db.update(newer)?.unwrap().revision;
        let releases = db.releases(project)?;
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[0]["current"], true);
        assert_eq!(releases[1]["current"], false);
        assert!(
            db.rollback_release(project, releases[0]["id"].as_str().unwrap())
                .is_err()
        );
        let prior = releases[1]["id"].as_str().unwrap();
        assert!(db.rollback_release(vm, prior).is_err());
        // Release history is independent of the shorter diagnostic history.
        db.connect()?
            .execute("DELETE FROM deployments WHERE project=?1", [project])?;
        let (version, source, commit, network) = db.rollback_release(project, prior)?;
        assert_eq!(version, 1);
        assert_eq!(commit, FIRST);
        assert!(!network);
        assert_ne!(
            db.service_config(vm)?,
            db.version_services(project, version)?
        );
        let attempt = db.start_deployment(project, rev, version, &source, "rollback")?;
        assert!(db.unpublish(project, rev, "alice").is_err());
        db.stage_target(project, &attempt, vm)?;
        db.record_stage(project, &attempt, "activate", "running", None, None, None)?;
        let save = |head: &str, setting| {
            db.save_deployed_publication(
                project, rev, "alice", vm, version, head, setting, &attempt,
            )
        };
        assert!(save(SECOND, network).is_err());
        assert!(save(&commit, !network).is_err());
        assert_eq!(db.publication(project)?, Some(serving));
        let restored = save(&commit, network)?;
        assert_eq!(restored.title, "Reading list");
        assert_eq!(restored.id, vm);
        assert_eq!(db.release(vm)?, Some((commit, false)));
        assert_eq!(db.service_config(vm)?, db.version_services(project, 1)?);
        assert_eq!(
            db.service_config(project)?,
            db.version_services(project, 2)?
        );
        assert_eq!(db.app(project)?, app);
        assert_eq!(db.releases(project)?[0]["id"], attempt);
        let item = db.deployment(project, &attempt, false)?.unwrap();
        assert_eq!(item["status"], "succeeded");
        assert_eq!(item["availability"], "live");
        assert_eq!(item["releaseCommit"], FIRST);
        assert_eq!(item["stages"][0]["status"], "succeeded");
        db.unpublish(project, rev, "alice")?;
        assert!(db.rollback_release(project, prior).is_err());
        Ok(())
    }

    #[test]
    fn failed_receipt_cannot_advance_the_catalog_or_release_history() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        let draft = edit(&db, db.create_for(brief(), "alice")?)?;
        let project = draft.id;
        let vm = MachineId::ephemeral();
        let live = db.save_publication(project, draft.revision, "alice", vm, 1, FIRST, true)?;
        let rev = edit(&db, draft)?.revision;
        let source = db.version_commit(project, 2)?.unwrap();
        let attempt = db.start_deployment(project, rev, 2, &source, "publish")?;
        db.stage_target(project, &attempt, vm)?;
        db.record_stage(project, &attempt, "activate", "running", None, None, None)?;
        db.connect()?.execute_batch(
            "CREATE TRIGGER fail_receipt BEFORE UPDATE OF status ON deployments
             WHEN NEW.status='succeeded' BEGIN SELECT RAISE(ABORT,'simulated failure'); END;",
        )?;
        assert!(
            db.save_deployed_publication(project, rev, "alice", vm, 2, SECOND, false, &attempt)
                .is_err()
        );
        assert_eq!(db.publication(project)?, Some(live));
        assert_eq!(db.releases(project)?.len(), 1);
        assert_eq!(db.deployments(project)?[0]["status"], "running");
        db.record_stage(project, &attempt, "recover", "running", None, None, None)?;
        let item = db.deployment(project, &attempt, false)?.unwrap();
        assert_eq!(item["stages"][0]["status"], "failed");
        assert_eq!(item["stages"][1]["status"], "running");
        db.record_stage(project, &attempt, "recover", "succeeded", None, None, None)?;
        db.finish_deployment(project, &attempt, "failed", "restored", None)?;
        assert_eq!(db.deployments(project)?[0]["availability"], "restored");
        Ok(())
    }
}
