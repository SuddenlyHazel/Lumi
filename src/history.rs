//! A draft's chat position and accepted Git commit advance in one transaction.
//! The VM owns the repository. The studio can list versions using SQLite alone.
use super::*;

#[cfg(any(test, feature = "microvm"))]
use crate::project_error::ProjectError;
#[cfg(any(test, feature = "microvm"))]
use serde_json::Value;

impl Workspace {
    /// Publish a finished VM copy as a new project. Recheck the source revision
    /// under the write lock since the original brief may change during copying.
    #[cfg(any(test, feature = "microvm"))]
    pub fn save_fork(
        &self,
        source_id: MachineId,
        revision: i64,
        owner: &str,
        dest: MachineId,
        commit: &str,
    ) -> Result<Project> {
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (brief, version, accepted, ready): (String, i64, String, bool) = tx
            .query_row(
                "SELECT d.body, v.version, v.commit_id, a.state ->> '$.ready'
                 FROM drafts d JOIN apps a ON a.project=d.id
                 JOIN app_versions v ON v.project=d.id
                 LEFT JOIN project_owners o ON o.project=d.id
                 WHERE d.id=?1 AND d.revision=?2 AND coalesce(o.user_id,'local')=?3
                 ORDER BY v.version DESC LIMIT 1",
                params![source_id, revision, owner],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
            .context(ProjectError::Conflict(
                "Could not copy this version. Reopen the project and try again.",
            ))?;
        ensure!(
            commit == accepted,
            ProjectError::Conflict("The copied Git commit differs from the saved version.")
        );
        let mut brief: Brief = serde_json::from_str(&brief)?;
        let summary = format!("Forked from {} (version {version})", brief.title);
        brief.title = format!("Fork of {}", brief.title)
            .chars()
            .take(100)
            .collect();
        brief.validate()?;
        let project = Self::insert_project(&tx, dest, brief, owner)?;
        // Only take the saved source. Start with an empty chat and no Pi
        // session, grants, tool activity or usage attributed to this project.
        let app = App {
            ready,
            ..App::default()
        };
        tx.execute(
            "INSERT INTO apps(project,state) VALUES (?1,?2)",
            params![dest, serde_json::to_string(&app)?],
        )?;
        tx.execute(
            "INSERT INTO app_versions(project,version,revision,commit_id,summary,services)
             SELECT ?1,1,1,commit_id,?2,services FROM app_versions
             WHERE project=?3 AND version=?4",
            params![dest, summary, source_id, version],
        )?;
        tx.commit()?;
        Ok(project)
    }

    pub fn app(&self, id: MachineId) -> Result<App> {
        let row = self
            .connect()?
            .query_row(
                "SELECT a.state, COALESCE(v.version, 0), v.commit_id
             FROM apps a LEFT JOIN app_versions v ON v.project=a.project
             WHERE a.project=?1 ORDER BY v.version DESC LIMIT 1",
                [id],
                |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((state, version, commit)) = row else {
            return Ok(App::default());
        };
        let mut app: App = serde_json::from_str(&state)?;
        app.version = version;
        app.commit = commit;
        Ok(app)
    }

    /// Static assets need only the accepted ID, even on a draft with a long chat.
    pub fn accepted_commit(&self, id: MachineId) -> Result<Option<String>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT commit_id FROM app_versions WHERE project=?1 ORDER BY version DESC LIMIT 1",
                [id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn versions(&self, id: MachineId) -> Result<Vec<Version>> {
        let db = self.connect()?;
        let mut query = db.prepare(
            "SELECT version, commit_id, created, summary
             FROM app_versions WHERE project=?1 ORDER BY version DESC",
        )?;
        let rows = query.query_map([id], |row| {
            Ok(Version {
                version: row.get(0)?,
                commit: row.get(1)?,
                created: row.get(2)?,
                summary: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Resolve a History entry to its accepted Git commit for comparison or restore.
    pub fn version_commit(&self, id: MachineId, version: i64) -> Result<Option<String>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT commit_id FROM app_versions WHERE project=?1 AND version=?2",
                params![id, version],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Available to the next agent even after a VM restart. Only store user-facing
    /// tool observations. Model credentials and internal provider output do not belong here.
    #[cfg(any(test, feature = "microvm"))]
    pub fn turns(&self, id: MachineId, limit: usize) -> Result<Vec<Value>> {
        let db = self.connect()?;
        let mut query = db.prepare(
            "SELECT json_object('revision', revision, 'created', created, 'before', before_version,
                'after', after_version, 'beforeCommit', before_commit, 'afterCommit', after_commit,
                'summary', summary, 'activity', json(activity))
             FROM app_turns WHERE project=?1 ORDER BY revision DESC LIMIT ?2",
        )?;
        let mut rows = query.query(params![id, i64::try_from(limit)?])?;
        let mut events = Vec::new();
        while let Some(row) = rows.next()? {
            events.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
        }
        Ok(events)
    }

    /// Accept a guest result only if its revision and starting commit still match.
    /// The guest must keep both commits reachable until the host acknowledges the save.
    #[cfg(any(test, feature = "microvm"))]
    pub fn save_turn(
        &self,
        mut project: Project,
        app: &mut App,
        evidence: TurnEvidence,
    ) -> Result<Option<Project>> {
        let mut db = self.connect()?;
        let tx = db.transaction()?;
        let id = project.id;
        // Claim the expected project revision before reading any source metadata.
        let brief: Option<String> = tx
            .query_row(
                "UPDATE drafts SET revision=revision+1, updated=unixepoch('subsec')
             WHERE id=?1 AND revision=?2 RETURNING body",
                params![id, project.revision],
                |r| r.get(0),
            )
            .optional()?;
        let Some(brief) = brief else { return Ok(None) };
        project.revision += 1;

        let previous = tx
            .query_row(
                "SELECT version,commit_id FROM app_versions WHERE project=?1
                 ORDER BY version DESC LIMIT 1",
                [&id],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        let (before, base) = match previous {
            Some((version, commit)) => (version, Some(commit)),
            None => (0, None),
        };
        let head = app
            .commit
            .as_deref()
            .filter(|id| valid_commit(id))
            .context("Missing or invalid Git commit.")?;
        if let Some(start) = evidence.base_commit.as_deref() {
            ensure!(valid_commit(start), "Invalid starting Git commit.");
            ensure!(
                base.as_deref().is_none_or(|saved| saved == start),
                ProjectError::Conflict(
                    "The edit started from a different Git commit. Reopen the project."
                )
            );
        }
        // An empty Git baseline has no History entry. Comparing commits also
        // detects changes to binary assets and permissions on the first edit.
        let start = base.as_deref().or(evidence.base_commit.as_deref());
        let changed = start != Some(head);
        let after = before + i64::from(changed);
        let accepted = (after > 0).then_some(head);
        if changed {
            tx.execute(
                "INSERT INTO app_versions(project,version,revision,commit_id,summary,services)
                 VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    id,
                    after,
                    project.revision,
                    head,
                    evidence.summary,
                    serde_json::to_string(&evidence.services)?,
                ],
            )?;
        }
        // Read the accepted version inside this transaction. A chat-only
        // turn cannot substitute a different set of exports in its receipt.
        if !evidence.port_requests.is_empty() {
            let raw: String = tx.query_row(
                "SELECT services FROM network_machines WHERE vm=?1 AND NOT published",
                [id],
                |row| row.get(0),
            )?;
            let config = serde_json::from_str(&raw)?;
            for request in evidence.port_requests {
                if request.matches(&config) {
                    request.insert(&tx, id)?;
                    if let Some(message) = app.history.last_mut() {
                        message.port_requests.push(request);
                    }
                }
            }
        }
        tx.execute(
            "INSERT INTO app_turns
                (project,revision,before_version,after_version,before_commit,after_commit,summary,activity,brief)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                id,project.revision,before,after,base,accepted,evidence.summary,
                serde_json::to_string(&evidence.activity)?,brief,
            ],
        )?;
        tx.execute(
            "INSERT INTO apps(project,state) VALUES(?1,?2)
             ON CONFLICT(project) DO UPDATE SET state=excluded.state",
            params![id, serde_json::to_string(&app)?],
        )?;
        tx.commit()?;
        app.version = after;
        if after == 0 {
            app.commit = None;
        }
        Ok(Some(project))
    }

    #[cfg(test)]
    pub fn finish_turn(&self, project: Project, app: &App) -> Result<Option<Project>> {
        self.save_turn(project, &mut app.clone(), TurnEvidence::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const FIRST: &str = "1111111111111111111111111111111111111111";
    const SECOND: &str = "2222222222222222222222222222222222222222";
    const THIRD: &str = "3333333333333333333333333333333333333333";
    const RESTORE: &str = "4444444444444444444444444444444444444444";

    fn project(site: &Workspace) -> Result<Project> {
        site.create(Brief {
            title: "Task list".into(),
            description: "A todo app".into(),
            starter: Starter::Blank,
        })
    }

    #[test]
    fn fork_has_its_own_owner_scoped_history_and_undo() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        let original = db.create_for(
            Brief {
                title: "É".repeat(100),
                description: "A todo app".into(),
                starter: Starter::Blank,
            },
            "alice",
        )?;
        let id = original.id;
        let mut app = App {
            ready: true,
            history: vec![Message {
                role: "user".into(),
                content: "Private instructions".into(),
                connection_requests: vec![],
                port_requests: vec![],
            }],
            pi: Some(PiSession {
                id: "old-session".into(),
                leaf: "old-leaf".into(),
            }),
            commit: Some(FIRST.into()),
            ..App::default()
        };
        let original = db
            .save_turn(original, &mut app, TurnEvidence::default())?
            .unwrap();
        app.commit = Some(SECOND.into());
        let original = db
            .save_turn(original, &mut app, TurnEvidence::default())?
            .unwrap();
        let sql = db.connect()?;
        sql.execute(
            "INSERT INTO connections VALUES ('a','alice','APP_KEY','api.example.com',zeroblob(24),zeroblob(16))",
            [],
        )?;
        sql.execute("INSERT INTO connection_grants VALUES (?1,'a')", [id])?;
        sql.execute(
            "INSERT INTO model_usage(user_id,project,model,started) VALUES ('alice',?1,'test',0)",
            [id],
        )?;
        let dest = MachineId::ephemeral();
        for (owner, commit) in [("bob", SECOND), ("local", SECOND), ("alice", FIRST)] {
            assert!(
                db.save_fork(id, original.revision, owner, dest, commit)
                    .is_err()
            );
            assert!(db.read(dest)?.is_none());
        }
        let fork = db.save_fork(id, original.revision, "alice", dest, SECOND)?;
        assert_eq!(fork.revision, 1);
        assert!(fork.brief.title.starts_with("Fork of É"));
        assert_eq!(fork.brief.title.chars().count(), 100);
        assert_eq!(fork.brief.description, original.brief.description);
        assert!(db.owns(dest, "alice")?);
        assert!(!db.owns(dest, "bob")?);
        assert!(!db.owns(dest, "local")?);
        let mut copy = db.app(dest)?;
        assert!(copy.ready);
        assert_eq!(copy.commit, app.commit);
        assert!(copy.history.is_empty() && copy.pi.is_none());
        assert!(db.turns(dest, 5)?.is_empty());
        assert_eq!(copy.version, 1);
        assert_eq!(db.versions(dest)?.len(), 1);
        assert_eq!(db.versions(dest)?[0].commit, SECOND);
        let inherited: bool = sql.query_row(
            "SELECT EXISTS(SELECT 1 FROM connection_grants WHERE project=?1)
                 OR EXISTS(SELECT 1 FROM model_usage WHERE project=?1)",
            [dest],
            |row| row.get(0),
        )?;
        assert!(!inherited);

        // Undo appends the earlier code as a new version. Version 2 remains
        // available to restore, and nothing changes in the original project.
        copy.commit = Some(THIRD.into());
        let fork = db
            .save_turn(fork, &mut copy, TurnEvidence::default())?
            .unwrap();
        assert_eq!(db.version_commit(dest, copy.version - 1)?.unwrap(), SECOND);
        copy.commit = Some(RESTORE.into());
        db.save_turn(fork, &mut copy, TurnEvidence::default())?
            .unwrap();
        let reopened = Workspace::open(dir.path())?;
        assert_eq!(reopened.app(dest)?.version, 3);
        assert_eq!(reopened.app(dest)?.commit.as_deref(), Some(RESTORE));
        assert_eq!(reopened.version_commit(dest, 2)?.unwrap(), THIRD);
        assert_eq!(reopened.app(id)?, app);
        assert_eq!(reopened.read(id)?.unwrap().revision, original.revision);
        Ok(())
    }

    #[test]
    fn fork_rejects_stale_and_missing_source_and_rolls_back_partial_writes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        let first = project(&db)?;
        let source = first.id;
        let dest = MachineId::ephemeral();
        assert!(db.save_fork(source, 1, "local", dest, FIRST).is_err());
        let app = App {
            ready: true,
            commit: Some(FIRST.into()),
            ..App::default()
        };
        let saved = db.finish_turn(first, &app)?.unwrap();
        assert!(db.save_fork(source, 1, "local", dest, FIRST).is_err());
        assert!(
            db.save_fork(source, saved.revision, "alice", dest, FIRST)
                .is_err()
        );
        assert!(
            db.save_fork(source, saved.revision, "local", dest, "")
                .is_err()
        );
        db.connect()?.execute_batch(
            "CREATE TRIGGER fail_fork BEFORE INSERT ON app_versions
             BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
        )?;
        assert!(
            db.save_fork(source, saved.revision, "local", dest, FIRST)
                .is_err()
        );
        assert!(db.read(dest)?.is_none());
        assert_eq!(db.app(dest)?, App::default());
        assert!(db.versions(dest)?.is_empty());
        db.connect()?.execute_batch("DROP TRIGGER fail_fork")?;
        let fork = db.save_fork(source, saved.revision, "local", dest, FIRST)?;
        assert_eq!(fork.brief.title, "Fork of Task list");
        assert!(db.owns(dest, "local")?);
        Ok(())
    }

    #[test]
    fn saving_source_requires_a_commit_and_leaves_the_draft_unchanged_on_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        let draft = project(&db)?;
        let mut app = App {
            ready: true,
            ..App::default()
        };
        for commit in [
            None,
            Some(" ".into()),
            Some("f".repeat(39)),
            Some("g".repeat(40)),
            Some("A".repeat(40)),
        ] {
            app.commit = commit;
            assert!(
                db.save_turn(draft.clone(), &mut app, TurnEvidence::default())
                    .is_err()
            );
            assert_eq!(db.read(draft.id)?.unwrap().revision, draft.revision);
            assert!(db.versions(draft.id)?.is_empty());
            assert!(db.turns(draft.id, 1)?.is_empty());
            assert_eq!(db.app(draft.id)?, App::default());
        }
        Ok(())
    }

    #[test]
    fn questions_and_brief_edits_leave_source_stable_and_restores_append() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        let project = project(&db)?;
        let id = project.id;
        let mut app = App {
            ready: true,
            commit: Some(FIRST.into()),
            ..Default::default()
        };
        let mut saved = db
            .save_turn(project, &mut app, TurnEvidence::default())?
            .unwrap();
        assert_eq!(app.summary()["ready"], true);
        saved.brief.title = "App".into();
        let saved = db.update(saved)?.unwrap();
        app.history.push(Message {
            role: "user".into(),
            content: "What changed?".into(),
            connection_requests: vec![],
            port_requests: vec![],
        });
        let saved = db
            .save_turn(saved, &mut app, TurnEvidence::default())?
            .unwrap();
        assert_eq!(app.version, 1);
        assert_eq!(db.versions(id)?.len(), 1);
        assert_eq!(db.app(id)?, app);

        app.commit = Some(SECOND.into());
        let evidence = TurnEvidence {
            summary: "Add a page".into(),
            activity: vec!["Opened the app".into()],
            ..Default::default()
        };
        let saved = db.save_turn(saved, &mut app, evidence)?.unwrap();
        let list = db.versions(id)?;
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].version, 2);
        assert_eq!(list[0].summary, "Add a page");
        assert_eq!(list[0].commit, SECOND);
        assert_eq!(list[1].commit, FIRST);
        let turns = db.turns(id, 2)?;
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0]["beforeCommit"], FIRST);
        assert_eq!(turns[0]["afterCommit"], SECOND);
        assert_eq!(turns[0]["activity"][0], "Opened the app");
        assert_eq!(turns[1]["before"], turns[1]["after"]);
        assert!(db.version_commit(id, 0)?.is_none());

        assert_eq!(db.version_commit(id, 1)?.unwrap(), FIRST);
        app.commit = Some(RESTORE.into());
        db.save_turn(saved, &mut app, TurnEvidence::default())?
            .unwrap();
        assert_eq!(app.version, 3);
        assert_eq!(db.version_commit(id, 2)?.unwrap(), SECOND);
        assert_eq!(db.app(id)?.history[0].content, "What changed?");
        let unknown = MachineId::ephemeral();
        assert!(db.versions(unknown)?.is_empty());
        assert!(db.turns(unknown, 10)?.is_empty());
        assert!(db.version_commit(unknown, 2)?.is_none());
        Ok(())
    }

    #[test]
    fn first_turn_distinguishes_binary_changes_from_an_empty_chat_turn() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        for (head, version) in [(BASE, 0), (FIRST, 1)] {
            let draft = project(&db)?;
            let id = draft.id;
            let mut app = App {
                commit: Some(head.into()),
                ..App::default()
            };
            let evidence = TurnEvidence {
                base_commit: Some(BASE.into()),
                ..Default::default()
            };
            db.save_turn(draft, &mut app, evidence)?.unwrap();
            let reopened = Workspace::open(dir.path())?;
            assert_eq!(reopened.app(id)?, app);
            assert_eq!(app.version, version);
            assert_eq!(app.commit.as_deref(), (version > 0).then_some(head));
            assert_eq!(i64::try_from(reopened.versions(id)?.len())?, version);
        }
        Ok(())
    }

    #[test]
    fn binary_only_git_commits_still_advance_the_preview() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        let first = project(&db)?;
        let id = first.id;
        let mut app = App {
            ready: true,
            commit: Some(FIRST.into()),
            ..Default::default()
        };
        let saved = db
            .save_turn(first, &mut app, TurnEvidence::default())?
            .unwrap();
        app.commit = Some(SECOND.into());
        let evidence = TurnEvidence {
            base_commit: Some(FIRST.into()),
            ..Default::default()
        };
        db.save_turn(saved, &mut app, evidence)?.unwrap();
        assert_eq!(app.version, 2);
        assert_eq!(db.version_commit(id, 1)?.unwrap(), FIRST);
        assert_eq!(db.app(id)?.commit.as_deref(), Some(SECOND));
        Ok(())
    }

    #[test]
    fn wrong_or_malformed_base_rejects_even_an_unchanged_turn() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        let mut app = App {
            ready: true,
            commit: Some(FIRST.into()),
            ..Default::default()
        };
        let draft = db
            .save_turn(project(&db)?, &mut app, TurnEvidence::default())?
            .unwrap();
        let mut candidate = app.clone();
        candidate.history.push(Message {
            role: "user".into(),
            content: "Question from a stale VM".into(),
            connection_requests: vec![],
            port_requests: vec![],
        });
        for head in [FIRST, SECOND] {
            candidate.commit = Some(head.into());
            for base in [BASE, "invalid"] {
                let evidence = TurnEvidence {
                    base_commit: Some(base.into()),
                    ..Default::default()
                };
                assert!(
                    db.save_turn(draft.clone(), &mut candidate, evidence)
                        .is_err()
                );
                assert_eq!(db.app(draft.id)?, app);
                assert_eq!(db.read(draft.id)?.unwrap().revision, draft.revision);
                assert_eq!(db.versions(draft.id)?.len(), 1);
                assert_eq!(db.turns(draft.id, 10)?.len(), 1);
            }
        }
        Ok(())
    }

    #[test]
    fn sqlite_keeps_metadata_and_the_accepted_commit_without_copying_source() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        let draft = project(&db)?;
        let app = App {
            ready: true,
            commit: Some(FIRST.into()),
            ..Default::default()
        };
        let saved = db.finish_turn(draft, &app)?.unwrap();
        let sql = db.connect()?;
        let state: String =
            sql.query_row("SELECT state FROM apps WHERE project=?1", [saved.id], |r| {
                r.get(0)
            })?;
        assert_eq!(
            serde_json::from_str::<Value>(&state)?,
            serde_json::json!({"ready":true,"history":[]})
        );
        let columns: String = sql.query_row(
            "SELECT group_concat(name) FROM pragma_table_info('app_versions')",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(
            columns,
            "project,version,revision,created,commit_id,summary,services"
        );
        let release_ids: bool = sql.query_row(
            "SELECT count(*)=1 AND min(name)='release_commit'
             FROM pragma_table_info('publications') WHERE name IN ('bundle','release_commit')",
            [],
            |r| r.get(0),
        )?;
        assert!(release_ids);
        Ok(())
    }

    #[test]
    fn failure_writing_current_app_rolls_back_all_history_and_metadata() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Workspace::open(dir.path())?;
        let first = project(&db)?;
        let mut app = App {
            ready: true,
            commit: Some(FIRST.into()),
            ..Default::default()
        };
        db.connect()?.execute_batch(
            "CREATE TRIGGER fail_save BEFORE INSERT ON apps
            BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
        )?;
        assert!(
            db.save_turn(first.clone(), &mut app, TurnEvidence::default())
                .is_err()
        );
        assert_eq!(app.version, 0);
        assert_eq!(db.read(first.id)?.unwrap().revision, first.revision);
        assert_eq!(db.app(first.id)?, App::default());
        assert!(db.versions(first.id)?.is_empty());
        assert!(db.turns(first.id, 10)?.is_empty());
        Ok(())
    }
}
