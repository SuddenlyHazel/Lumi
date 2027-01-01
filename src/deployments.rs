//! Private deployment history belongs to the draft, including diagnostics
//! collected on its serving VM. Only release metadata outlives the history.
use super::*;
use serde_json::Value;

impl Workspace {
    /// Callers bind the draft using the signed-in owner or the Pi session.
    /// An attempt ID alone must never grant access to another draft.
    pub(crate) fn deployments(&self, project: MachineId) -> Result<Vec<Value>> {
        self.attempts(project, None, false)
    }

    pub(crate) fn deployment(
        &self,
        project: MachineId,
        id: &str,
        include_output: bool,
    ) -> Result<Option<Value>> {
        Ok(self.attempts(project, Some(id), include_output)?.pop())
    }

    fn attempts(
        &self,
        project: MachineId,
        id: Option<&str>,
        include_output: bool,
    ) -> Result<Vec<Value>> {
        let db = self.connect()?;
        // Select the entire timeline in one snapshot. Never load output for
        // lists or unauthorized readers, even between expiry sweeps.
        let mut query = db.prepare(
            "SELECT json_object(
                'id',d.id,'revision',d.revision,'version',d.version,'kind',d.kind,
                'sourceCommit',d.source_commit,'releaseCommit',d.release_commit,
                'startedAt',d.started_at,'finishedAt',d.finished_at,
                'status',d.status,'availability',d.availability,'error',d.error,
                'stages',json((
                    SELECT json_group_array(json_patch(
                        json_object('stage',stage,'startedAt',started_at,
                                    'finishedAt',finished_at,'status',status),
                        json_object('reason',reason,'exitCode',exit_code,
                                    'output',CASE WHEN ?3 AND started_at > unixepoch('now','-7 days')
                                                  THEN output END,
                                    'truncated',json(CASE WHEN truncated THEN 'true' END))
                    ) ORDER BY rowid)
                    FROM deployment_stages WHERE deployment=d.id
                )))
             FROM deployments d
             WHERE d.project=?1 AND (?2 IS NULL OR d.id=?2)
             ORDER BY d.rowid DESC",
        )?;
        let rows = query.query_map(params![project, id, include_output], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(any(test, feature = "microvm"))]
pub(crate) mod writes {
    use super::*;
    use crate::project_error::ProjectError;
    use regex::Regex;
    use std::sync::LazyLock;
    use uuid::Uuid;

    const OUTPUT_LIMIT: usize = 64 * 1024;

    /// Drop suspicious lines before truncating. Otherwise the retained tail
    /// could begin after the prefix identifying a secret.
    pub(crate) fn diagnostic(text: &str, limit: usize) -> (String, bool) {
        static SECRET: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r#"(?ix)
                (?:authorization|cookie)["']?\s*[:=]
                | \b(?:bearer\s+|sk-|gh[pousr]_|github_pat_|AKIA[0-9A-Z]{16})
                | --(?:password|token|secret|api-key)\s+
                | ://[^/\s]*@
                | (?:token|key|secret|password|passwd|credential|cookie)s?["']?\s*[:=]
            "#,
            )
            .unwrap()
        });
        let mut output = String::new();
        let mut private_key = false;
        for line in text.split_inclusive('\n') {
            if line.contains("-----BEGIN ") && line.contains("PRIVATE KEY-----") {
                private_key = true;
            }
            if private_key || SECRET.is_match(line) {
                output.push_str("[redacted]\n");
            } else {
                output.push_str(line);
            }
            if line.contains("-----END ") && line.contains("PRIVATE KEY-----") {
                private_key = false;
            }
        }
        let start = output.ceil_char_boundary(output.len().saturating_sub(limit));
        output.drain(..start);
        (output, start > 0 || text.starts_with("[truncated]\n"))
    }

    // Reasons and errors are short host-provided explanations visible to Pi.
    // Guest diagnostics must use the private output field.
    fn message(text: &str) -> String {
        diagnostic(text, 1024).0
    }

    impl Workspace {
        #[expect(clippy::too_many_arguments)]
        pub(crate) fn record_stage(
            &self,
            project: MachineId,
            id: &str,
            stage: &str,
            status: &str,
            reason: Option<&str>,
            exit_code: Option<i32>,
            output: Option<&str>,
        ) -> Result<()> {
            let (output, truncated) = output.map(|text| diagnostic(text, OUTPUT_LIMIT)).unzip();
            let mut db = self.connect()?;
            let tx = db.transaction()?;
            // A worker or host failure can interrupt a stage without emitting
            // its final event. Don't count recovery time as installation time.
            if status == "running" && matches!(stage, "recover" | "cleanup") {
                tx.execute(
                    "UPDATE deployment_stages SET status='failed', finished_at=unixepoch('subsec')
                     WHERE deployment=?1 AND status='running'",
                    [id],
                )?;
            }
            let written = tx.execute(
                "INSERT INTO deployment_stages
                    (deployment,stage,status,finished_at,reason,exit_code,output,truncated)
                 SELECT id,?3,?4,CASE WHEN ?4!='running' THEN unixepoch('subsec') END,
                        ?5,?6,?7,coalesce(?8,0)
                 FROM deployments WHERE project=?1 AND id=?2 AND status='running'
                 ON CONFLICT(deployment,stage) DO UPDATE SET
                    status=excluded.status,finished_at=excluded.finished_at,
                    reason=excluded.reason,exit_code=excluded.exit_code,
                    output=coalesce(excluded.output,output),truncated=coalesce(?8,truncated)
                 WHERE deployment_stages.status='running'",
                params![
                    project,
                    id,
                    stage,
                    status,
                    reason.map(message),
                    exit_code,
                    output,
                    truncated
                ],
            )?;
            ensure!(written == 1, "Deployment is no longer running.");
            tx.commit()?;
            Ok(())
        }

        pub(crate) fn start_deployment(
            &self,
            project: MachineId,
            revision: i64,
            version: i64,
            source_commit: &str,
            kind: &str,
        ) -> Result<String> {
            let id = Uuid::new_v4().to_string();
            let mut db = self.connect()?;
            let tx = db.transaction()?;
            let started = tx.execute(
                "INSERT INTO deployments(id,project,revision,version,source_commit,kind,availability)
                 SELECT ?1,d.id,d.revision,?4,?5,?6,
                        CASE WHEN ?6='test' OR p.active THEN 'unchanged' ELSE 'unpublished' END
                 FROM drafts d
                 LEFT JOIN publications p ON p.project=d.id
                 LEFT JOIN app_versions v ON v.project=d.id AND v.version=?4
                 WHERE d.id=?2 AND d.revision=?3
                   AND (?6='test' OR EXISTS (SELECT 1 FROM project_owners WHERE project=d.id))
                   AND (v.commit_id=?5 OR (?6='test' AND ?4=0 AND ?5=''))
                   AND CASE WHEN ?6='rollback' THEN p.active AND EXISTS (
                       SELECT 1 FROM releases WHERE project=d.id AND version=?4
                         AND rowid < (SELECT max(rowid) FROM releases WHERE project=d.id))
                       ELSE coalesce((SELECT max(version) FROM app_versions WHERE project=d.id),0)=?4 END
                 ON CONFLICT(project) WHERE status='running' DO NOTHING",
                params![id,project,revision,version,source_commit,kind],
            )?;
            ensure!(
                started == 1,
                ProjectError::Conflict(
                    "The project changed or a deployment is already running. Reopen the project and try again."
                )
            );
            tx.execute(
                "DELETE FROM deployments WHERE rowid IN (
                   SELECT rowid FROM deployments WHERE project=?1 ORDER BY rowid DESC LIMIT -1 OFFSET 20)",
                [project],
            )?;
            tx.commit()?;
            Ok(id)
        }

        // Journal the destination before booting a candidate. An interrupted
        // first publish has no row in publications to identify its disk.
        pub(crate) fn stage_target(
            &self,
            project: MachineId,
            id: &str,
            target: MachineId,
        ) -> Result<()> {
            let changed = self.connect()?.execute(
                "UPDATE deployments SET target=?3, availability=CASE
                    WHEN availability='unchanged' THEN 'updating' ELSE availability END
                 WHERE project=?1 AND id=?2 AND status='running' AND kind!='test'
                   AND NOT EXISTS (SELECT 1 FROM network_machines WHERE vm=?3
                                   AND (project!=?1 OR NOT published))",
                params![project, id, target],
            )?;
            ensure!(changed == 1, "Deployment is no longer running.");
            Ok(())
        }

        /// Only an unregistered candidate can be deleted. Even a disabled
        /// publication owns a disk and may have user data to keep.
        pub(crate) fn interrupted_targets(&self) -> Result<Vec<(MachineId, bool)>> {
            let db = self.connect()?;
            let mut query = db.prepare(
                "SELECT target, NOT EXISTS (SELECT 1 FROM network_machines WHERE vm=target)
                 FROM deployments WHERE status='running' AND target IS NOT NULL",
            )?;
            let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        }

        pub(crate) fn finish_deployment(
            &self,
            project: MachineId,
            id: &str,
            status: &str,
            availability: &str,
            error: Option<&str>,
        ) -> Result<()> {
            let mut db = self.connect()?;
            let tx = db.transaction()?;
            Self::complete_attempt(&tx, project, id, status, availability, error, None)?;
            tx.commit()?;
            Ok(())
        }

        pub(in crate::store) fn complete_attempt(
            tx: &rusqlite::Transaction<'_>,
            project: MachineId,
            id: &str,
            status: &str,
            availability: &str,
            error: Option<&str>,
            release: Option<&str>,
        ) -> Result<()> {
            let changed = tx.execute(
                "UPDATE deployments SET status=?3,availability=?4,error=?5,release_commit=?6,
                       finished_at=unixepoch('subsec')
                 WHERE project=?1 AND id=?2 AND status='running'
                   AND (?3!='succeeded' OR kind='test' OR ?6 IS NOT NULL)",
                params![
                    project,
                    id,
                    status,
                    availability,
                    error.map(message),
                    release
                ],
            )?;
            ensure!(changed == 1, "Deployment is no longer running.");
            tx.execute(
                "UPDATE deployment_stages SET status=?2,finished_at=unixepoch('subsec')
                 WHERE deployment=?1 AND status='running'",
                params![id, status],
            )?;
            Ok(())
        }

        pub(crate) fn expire_deployment_output(&self) -> Result<()> {
            self.connect()?.execute(
                "UPDATE deployment_stages SET output=NULL
                 WHERE output IS NOT NULL AND started_at <= unixepoch('now','-7 days')",
                [],
            )?;
            Ok(())
        }

        /// Only the serving process can declare unfinished attempts interrupted.
        /// A separate MCP command can open the same workspace during a publish.
        pub(crate) fn interrupt_deployments(&self) -> Result<()> {
            let mut db = self.connect()?;
            let tx = db.transaction()?;
            tx.execute(
                "UPDATE deployments SET status='interrupted',finished_at=unixepoch('subsec'),
                    error='The server stopped before the deployment finished.',
                    availability=CASE WHEN availability='updating' THEN 'unknown' ELSE availability END
                 WHERE status='running'",
                [],
            )?;
            tx.execute(
                "UPDATE deployment_stages SET status='interrupted',finished_at=unixepoch('subsec')
                 WHERE status='running'",
                [],
            )?;
            tx.commit()?;
            self.expire_deployment_output()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(site: &Workspace, owner: &str) -> Result<Project> {
        site.create_for(
            Brief {
                title: "Weather".into(),
                description: String::new(),
                starter: Starter::Blank,
            },
            owner,
        )
    }

    #[test]
    fn output_is_private_bounded_redacted_and_expires_separately() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let p = draft(&site, "alice")?;
        let other = draft(&site, "bob")?;
        let id = site.start_deployment(p.id, p.revision, 0, "", "test")?;
        site.record_stage(p.id, &id, "build", "running", None, None, None)?;
        let log = format!(
            "{}\nAPI_KEY=private1\nAuthorization: Basic private2\nSet-Cookie: private3\n\
             https://user:private4@host/path\n{{\"password\":\"private5\"}}\n\
             -----BEGIN PRIVATE KEY-----\nprivate6\n-----END PRIVATE KEY-----\nbuild failed",
            "📦".repeat(17000),
        );
        site.record_stage(
            p.id,
            &id,
            "build",
            "failed",
            Some("build_failed"),
            Some(17),
            Some(&log),
        )?;
        site.finish_deployment(p.id, &id, "failed", "unchanged", None)?;
        assert!(site.deployment(other.id, &id, true)?.is_none());
        assert!(site.deployments(other.id)?.is_empty());
        let metadata = site.deployments(p.id)?.remove(0);
        assert_eq!(site.deployment(p.id, &id, false)?.unwrap(), metadata);
        assert!(metadata["stages"][0].get("output").is_none());
        let detail = || -> Result<Value> { Ok(site.deployment(p.id, &id, true)?.unwrap()) };
        let record = detail()?;
        assert_eq!(record["stages"].as_array().unwrap().len(), 1);
        let stage = &record["stages"][0];
        assert_eq!(stage["status"], "failed");
        assert_eq!(stage["reason"], "build_failed");
        assert_eq!(stage["exitCode"], 17);
        assert_eq!(stage["truncated"], true);
        let db = site.connect()?;
        let saved: String =
            db.query_row("SELECT output FROM deployment_stages", [], |r| r.get(0))?;
        assert_eq!(saved, stage["output"]);
        assert!(saved.len() <= 65536);
        assert!(saved.starts_with('📦') && saved.ends_with("build failed"));
        assert!(saved.contains("[redacted]") && !saved.contains("private"));
        db.execute(
            "UPDATE deployment_stages SET started_at=unixepoch('now','-8 days')",
            [],
        )?;
        assert!(detail()?["stages"][0].get("output").is_none());
        site.expire_deployment_output()?;
        assert!(
            db.query_row("SELECT output IS NULL FROM deployment_stages", [], |r| r
                .get::<_, bool>(
                0
            ))?
        );
        assert_eq!(detail()?["stages"][0]["exitCode"], 17);
        Ok(())
    }

    #[test]
    fn only_the_server_interrupts_abandoned_work_and_releases_the_draft() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let p = draft(&site, "alice")?;
        let other = draft(&site, "bob")?;
        let start = |p: &Project| site.start_deployment(p.id, p.revision, 0, "", "test");
        let id = start(&p)?;
        assert!(start(&p).is_err());
        assert!(
            site.start_deployment(p.id, p.revision + 1, 0, "", "test")
                .is_err()
        );
        assert!(
            site.finish_deployment(other.id, &id, "failed", "unchanged", None)
                .is_err()
        );
        let independent = start(&other)?;
        site.finish_deployment(other.id, &independent, "succeeded", "unchanged", None)?;
        site.record_stage(p.id, &id, "build", "succeeded", None, None, None)?;
        site.record_stage(p.id, &id, "start", "running", None, None, None)?;
        assert!(
            site.stage_target(p.id, &id, MachineId::ephemeral())
                .is_err()
        );
        let server = Workspace::open(dir.path())?;
        assert_eq!(server.deployments(p.id)?[0]["status"], "running");
        server.interrupt_deployments()?;
        let item = &server.deployments(p.id)?[0];
        assert_eq!(item["status"], "interrupted");
        assert_eq!(item["availability"], "unchanged");
        assert_eq!(item["stages"][0]["status"], "succeeded");
        assert_eq!(item["stages"][1]["status"], "interrupted");
        assert!(item["stages"][1]["finishedAt"].is_number());
        assert_eq!(server.deployments(other.id)?[0]["status"], "succeeded");
        let next = start(&p)?;
        assert!(
            site.record_stage(p.id, &id, "start", "succeeded", None, None, None)
                .is_err()
        );
        assert!(
            site.finish_deployment(p.id, &id, "failed", "unchanged", None)
                .is_err()
        );
        assert_eq!(server.deployments(p.id)?[0]["id"], next);
        Ok(())
    }

    #[test]
    fn startup_only_discards_an_unregistered_first_publication() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let source = "a".repeat(40);
        let p = site
            .finish_turn(
                draft(&site, "alice")?,
                &App {
                    commit: Some(source.clone()),
                    ready: true,
                    ..Default::default()
                },
            )?
            .unwrap();
        let vm = MachineId::ephemeral();
        let begin = || -> Result<()> {
            let id = site.start_deployment(p.id, p.revision, 1, &source, "publish")?;
            assert!(site.stage_target(p.id, &id, p.id).is_err());
            site.stage_target(p.id, &id, vm)?;
            Ok(())
        };
        begin()?;
        assert_eq!(site.interrupted_targets()?, [(vm, true)]);
        site.interrupt_deployments()?;
        assert!(site.interrupted_targets()?.is_empty());
        assert_eq!(site.deployments(p.id)?[0]["availability"], "unpublished");
        site.save_publication(p.id, p.revision, "alice", vm, 1, &"b".repeat(40), false)?;
        begin()?;
        assert_eq!(site.interrupted_targets()?, [(vm, false)]);
        site.interrupt_deployments()?;
        assert_eq!(site.deployments(p.id)?[0]["availability"], "unknown");
        site.unpublish(p.id, p.revision, "alice")?;
        begin()?;
        assert_eq!(site.interrupted_targets()?, [(vm, false)]);
        site.interrupt_deployments()?;
        assert_eq!(site.deployments(p.id)?[0]["availability"], "unpublished");
        Ok(())
    }

    #[test]
    fn retention_drops_attempts_and_their_diagnostics_only_within_the_draft() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let p = draft(&site, "local")?;
        let other = draft(&site, "alice")?;
        let run = |p: &Project| -> Result<String> {
            let id = site.start_deployment(p.id, p.revision, 0, "", "test")?;
            site.record_stage(p.id, &id, "prepare", "succeeded", None, None, Some("log"))?;
            site.finish_deployment(p.id, &id, "succeeded", "unchanged", None)?;
            Ok(id)
        };
        let first = run(&p)?;
        let preserved = run(&other)?;
        // Seed the rest of the history in a single transaction.
        site.connect()?.execute(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<19)
             INSERT INTO deployments(id,project,revision,version,source_commit,kind,status,finished_at,availability)
             SELECT x,?1,1,0,'','test','succeeded',unixepoch(),'unchanged' FROM n",
            [p.id],
        )?;
        run(&p)?;
        assert_eq!(site.deployments(p.id)?.len(), 20);
        assert!(site.deployment(p.id, &first, true)?.is_none());
        assert!(site.deployment(other.id, &preserved, true)?.is_some());
        let rows: i64 = site.connect()?.query_row(
            "SELECT count(*) FROM deployment_stages WHERE deployment=?1",
            [first],
            |row| row.get(0),
        )?;
        assert_eq!(rows, 0);
        Ok(())
    }
}
